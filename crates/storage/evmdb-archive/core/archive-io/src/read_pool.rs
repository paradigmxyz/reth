//! Persistent single-issuer rings. Only the coordinator touches all the
//! completion lines; workers never contend on a shared countdown or queue.
use crate::uring::syscall6;
use crate::{Completion, FileSlot, IoEngine, IoOp, IoStats, MAX_FILES, UringConfig, UringIo};
use archive_primitives::{Error, PAGE_SIZE, Result};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

const MAX_RINGS: usize = 32;

/// Indexes the most recent successful registration in input order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadReq {
    pub file_idx: u16,
    pub offset: u64,
    pub len: u32,
}

// Even epochs, low bit reserved for sleepers. A worker cannot miss an
// epoch (even at wraparound): the next dispatch waits for every worker.
#[derive(Default, Debug)]
#[repr(align(64))]
struct Epoch(AtomicU32);

impl Epoch {
    const PARKED: u32 = 1;
    const WAIT_PRIVATE: usize = 128;
    const WAKE_PRIVATE: usize = 129;

    fn futex(&self, op: usize, value: u32) {
        const SYS_FUTEX: usize = 202;
        // SAFETY: aligned, live 32-bit futex word. No timeout or second
        // address. Spurious wakes, EINTR and EAGAIN all recheck the epoch.
        unsafe {
            syscall6(
                SYS_FUTEX,
                self.0.as_ptr() as usize,
                op,
                value as usize,
                0,
                0,
                0,
            );
        }
    }

    fn publish(&self, next: u32) {
        if self.0.swap(next, Ordering::Release) & Self::PARKED != 0 {
            self.futex(Self::WAKE_PRIVATE, i32::MAX as u32);
        }
    }

    fn wait(&self, prev: u32, mut spins: usize) -> u32 {
        loop {
            let word = self.0.load(Ordering::Acquire);
            let epoch = word & !Self::PARKED;
            if epoch != prev {
                return epoch;
            }
            if spins > 0 {
                spins -= 1;
                std::hint::spin_loop();
            } else if word & Self::PARKED != 0
                || self
                    .0
                    .compare_exchange(
                        prev,
                        prev | Self::PARKED,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                self.futex(Self::WAIT_PRIVATE, prev | Self::PARKED);
            }
        }
    }
}

#[repr(align(64))]
enum Job<'a> {
    Idle,
    Pin(&'a AtomicBool),
    Register(&'a [String]),
    Read(&'a [ReadReq], &'a mut [u8], usize),
    Done(Result<IoStats>),
}

#[derive(Debug)]
struct Shared {
    jobs: AtomicPtr<()>,
    spins: usize,
    start: Epoch,
    done: Box<[Epoch]>,
}

impl Shared {
    fn start(&self, jobs: *mut ()) -> u32 {
        let prev = self.start.0.load(Ordering::Relaxed) & !Epoch::PARKED;
        self.jobs.store(jobs, Ordering::Relaxed);
        self.start.publish(prev.wrapping_add(2));
        prev
    }
}

/// A pool has one batch coordinator at a time. Overlapping calls fail
/// immediately with EBUSY rather than blocking or racing on caller buffers.
/// Independent pools can read the same immutable files concurrently.
#[derive(Debug)]
pub struct UringReadPool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    busy: AtomicBool,
    file_count: AtomicUsize,
    cfg: UringConfig,
    buffers_registered: bool,
}

struct Coordinator<'a>(&'a AtomicBool);

impl Drop for Coordinator<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl UringReadPool {
    /// One ring per available CPU (at most 16), QD64, 4 KiB slots,
    /// O_DIRECT. At most 4 MiB of pinned buffers, leaving room for the
    /// kernel queues under an 8 MiB locked-memory limit.
    pub fn for_sectors(root: &Path) -> Result<Self> {
        let rings = thread::available_parallelism().map_or(1, |n| n.get().min(16));
        Self::new(root, rings, 64, PAGE_SIZE, true)
    }

    /// Create 1..=32 persistent rings with 1..=256 page-multiple buffers each.
    pub fn new(
        root: &Path,
        num_rings: usize,
        qd_per_ring: usize,
        buf_size: usize,
        direct_io: bool,
    ) -> Result<Self> {
        if !(1..=MAX_RINGS).contains(&num_rings) || !(1..=256).contains(&qd_per_ring) {
            return Err(Error::InvalidConfig("expected 1..=32 rings and QD 1..=256"));
        }
        let cfg = UringConfig {
            sq_entries: qd_per_ring as u32,
            buf_count: qd_per_ring,
            buf_size,
            direct_io,
        };
        let mut pool = Self {
            shared: Arc::new(Shared {
                jobs: AtomicPtr::default(),
                // With more workers than CPUs, spinning starves the next
                // issuer. Park promptly instead of burning a scheduling slice.
                spins: if num_rings > thread::available_parallelism().map_or(1, |n| n.get()) {
                    8
                } else {
                    1024
                },
                start: Epoch::default(),
                done: (0..num_rings).map(|_| Epoch::default()).collect(),
            }),
            workers: Vec::with_capacity(num_rings),
            busy: AtomicBool::new(false),
            file_count: AtomicUsize::new(0),
            cfg,
            buffers_registered: true,
        };
        // Startup only. On any error Drop wakes and joins even a partially
        // constructed pool. Never move a ring off its creating thread.
        let (tx, rx) = mpsc::channel();
        for i in 0..num_rings {
            let shared = pool.shared.clone();
            let root = root.to_owned();
            let ready = tx.clone();
            let handle = thread::Builder::new()
                .name(format!("archive-ring-{i}"))
                .spawn(move || {
                    let mut worker = match Worker::new(&root, cfg) {
                        Ok(worker) => worker,
                        Err(e) => {
                            let _ = ready.send(Err(e));
                            return;
                        }
                    };
                    if ready.send(Ok(())).is_ok() {
                        drop(ready);
                        worker.run(&shared, i);
                    }
                })
                .map_err(|e| Error::Io {
                    errno: e.raw_os_error().unwrap_or(11),
                    context: "spawn ring worker",
                })?;
            pool.workers.push(handle);
        }
        drop(tx);
        for _ in 0..num_rings {
            rx.recv().map_err(|_| Error::Io {
                errno: 5,
                context: "ring worker startup",
            })??;
        }
        let pinned = AtomicBool::new(true);
        let mut jobs = [const { Job::Idle }; MAX_RINGS];
        for job in &mut jobs[..num_rings] {
            *job = Job::Pin(&pinned);
        }
        pool.dispatch(&pool.acquire()?, &mut jobs)?;
        pool.buffers_registered = pinned.into_inner();
        Ok(pool)
    }

    pub fn num_rings(&self) -> usize {
        self.workers.len()
    }

    /// True if all rings pinned their buffers. Direct I/O is independent.
    pub fn buffers_registered(&self) -> bool {
        self.buffers_registered
    }

    fn acquire(&self) -> Result<Coordinator<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| Error::Io {
                errno: 16,
                context: "read pool busy",
            })?;
        Ok(Coordinator(&self.busy))
    }

    /// Replace the entire table. A failed open invalidates the table until
    /// successful re-registration; mixed file indices are never exposed.
    pub fn register_read_files(&self, names: &[String]) -> Result<()> {
        if names.len() > MAX_FILES {
            return Err(Error::InvalidInput("too many read files"));
        }
        let guard = self.acquire()?;
        self.file_count.store(0, Ordering::Relaxed);
        let mut jobs = [const { Job::Idle }; MAX_RINGS];
        for job in &mut jobs[..self.num_rings()] {
            *job = Job::Register(names);
        }
        self.dispatch(&guard, &mut jobs)?;
        self.file_count.store(names.len(), Ordering::Relaxed);
        Ok(())
    }

    /// Write each exact read at `i * stride`, preserving any padding. The
    /// final slot needs only its requested bytes. Stats cover this call only;
    /// each nonempty queue-depth wave counts as one batch. On I/O error some
    /// output may be populated, but all workers have stopped using it.
    pub fn read_sectors_parallel(
        &self,
        reqs: &[ReadReq],
        out_bytes: &mut [u8],
        stride: usize,
    ) -> Result<IoStats> {
        let Some(last) = reqs.last() else {
            return Ok(IoStats::default());
        };
        let guard = self.acquire()?;
        let file_count = self.file_count.load(Ordering::Relaxed);
        let needed = (reqs.len() - 1)
            .checked_mul(stride)
            .and_then(|n| n.checked_add(last.len as usize));
        if needed.is_none_or(|n| n > out_bytes.len())
            || reqs.iter().any(|r| {
                r.file_idx as usize >= file_count
                    || r.len == 0
                    || r.len as usize > stride
                    || !IoOp::read(0, FileSlot(r.file_idx), r.offset, r.len, 0)
                        .valid_range(self.cfg.buf_size, self.cfg.direct_io)
            })
        {
            return Err(Error::InvalidInput(
                "invalid read pool request or output range",
            ));
        }

        let n = self.num_rings();
        let mut jobs = [const { Job::Idle }; MAX_RINGS];
        let (mut requests, mut bytes) = (reqs, out_bytes);
        for (i, job) in jobs[..n.min(reqs.len())].iter_mut().enumerate() {
            let count = reqs.len() / n + usize::from(i < reqs.len() % n);
            let (chunk, rest) = requests.split_at(count);
            let width = count.saturating_mul(stride).min(bytes.len());
            let (dst, tail) = bytes.split_at_mut(width);
            *job = Job::Read(chunk, dst, stride);
            (requests, bytes) = (rest, tail);
        }
        self.dispatch(&guard, &mut jobs)
    }

    fn dispatch(
        &self,
        _guard: &Coordinator<'_>,
        jobs: &mut [Job<'_>; MAX_RINGS],
    ) -> Result<IoStats> {
        // SAFETY invariant for Worker::run: the coordinator exclusively lends
        // one disjoint job to each worker. No fallible/panicking operations
        // or early exits between publication and *all* acquire acknowledgments.
        let prev = self.shared.start(jobs.as_mut_ptr().cast());
        for done in &self.shared.done {
            done.wait(prev, self.shared.spins);
        }
        let mut total = IoStats::default();
        for job in &mut jobs[..self.num_rings()] {
            let Job::Done(result) = std::mem::replace(job, Job::Idle) else {
                return Err(Error::Io {
                    errno: 5,
                    context: "missing worker result",
                });
            };
            let stats = result?;
            total.reads += stats.reads;
            total.read_bytes += stats.read_bytes;
            total.batches += stats.batches;
        }
        Ok(total)
    }
}

impl Drop for UringReadPool {
    fn drop(&mut self) {
        self.shared.start(std::ptr::null_mut());
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

struct Worker {
    io: UringIo,
    opened: u16,
    ops: Vec<IoOp>,
    cqes: Vec<Completion>,
}

impl Worker {
    fn new(root: &Path, cfg: UringConfig) -> Result<Self> {
        let io = UringIo::setup(root, cfg)?;
        if !io.files_registered() {
            return Err(Error::Unsupported("read pool requires fixed files"));
        }
        Ok(Self {
            io,
            opened: 0,
            ops: vec![IoOp::fdatasync(0, FileSlot(0)); cfg.buf_count],
            cqes: vec![Completion::default(); cfg.buf_count],
        })
    }

    fn run(&mut self, shared: &Shared, idx: usize) {
        let mut epoch = 0;
        let mut poisoned = false;
        loop {
            epoch = shared.start.wait(epoch, shared.spins);
            let jobs = shared.jobs.load(Ordering::Relaxed);
            if jobs.is_null() {
                return;
            }
            // SAFETY: the start acquire publishes the coordinator's array
            // (idx < num_rings <= MAX_RINGS). Only this worker accesses
            // element idx, and never after its done release. No borrow escapes
            // this iteration, including on error or unwinding.
            let job = unsafe { &mut *jobs.cast::<Job<'_>>().add(idx) };
            let result = if poisoned {
                Err(Error::Io {
                    errno: 5,
                    context: "poisoned read worker",
                })
            } else {
                catch_unwind(AssertUnwindSafe(|| match job {
                    Job::Pin(pinned) => {
                        self.io.register_buffers()?;
                        if !self.io.buffers_registered() {
                            pinned.store(false, Ordering::Relaxed);
                        }
                        Ok(IoStats::default())
                    }
                    Job::Register(names) => self.register(names),
                    Job::Read(reqs, dst, stride) => self.read(reqs, dst, *stride),
                    _ => Ok(IoStats::default()),
                }))
                .unwrap_or_else(|_| {
                    poisoned = true;
                    Err(Error::Io {
                        errno: 5,
                        context: "read worker panicked",
                    })
                })
            };
            *job = Job::Done(result);
            shared.done[idx].publish(epoch);
        }
    }

    fn register(&mut self, names: &[String]) -> Result<IoStats> {
        while self.opened != 0 {
            self.io.close_file(FileSlot(self.opened - 1))?;
            self.opened -= 1;
        }
        for name in names {
            let slot = self.io.open_file_ro(name)?;
            debug_assert_eq!(slot, FileSlot(self.opened));
            self.opened += 1;
            if !self.io.files_registered() {
                return Err(Error::Unsupported("read pool requires fixed-file updates"));
            }
        }
        Ok(IoStats::default())
    }

    fn read(&mut self, reqs: &[ReadReq], dst: &mut [u8], stride: usize) -> Result<IoStats> {
        self.io.reset_stats();
        let mut slots = dst.chunks_mut(stride);
        for wave in reqs.chunks(self.ops.len()) {
            let ops = &mut self.ops[..wave.len()];
            for (i, (op, r)) in ops.iter_mut().zip(wave).enumerate() {
                *op = IoOp::read(i as u64, FileSlot(r.file_idx), r.offset, r.len, i as u16);
            }
            let n = self.io.submit_and_wait(ops, &mut self.cqes)?;
            verify(wave, &self.cqes[..n])?;
            for (i, (r, slot)) in wave.iter().zip(&mut slots).enumerate() {
                let len = r.len as usize;
                slot[..len].copy_from_slice(&self.io.buf(i as u16)[..len]);
            }
        }
        Ok(self.io.stats())
    }
}

fn verify(wave: &[ReadReq], cqes: &[Completion]) -> Result<()> {
    const BAD: Error = Error::Io {
        errno: 5,
        context: "short or invalid read completion",
    };
    if cqes.len() != wave.len() {
        return Err(BAD);
    }
    let mut seen = [0u64; 4];
    for c in cqes {
        let idx = c.id as usize;
        let req = wave.get(idx).ok_or(BAD)?;
        if c.res < 0 {
            return Err(Error::Io {
                errno: c.res.saturating_neg(),
                context: "read pool read",
            });
        }
        let bit = 1u64 << (idx % 64);
        if c.res as u32 != req.len || seen[idx / 64] & bit != 0 {
            return Err(BAD);
        }
        seen[idx / 64] |= bit;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_out_of_order_completions_only() {
        let first = ReadReq {
            file_idx: 0,
            offset: 0,
            len: 512,
        };
        let wave = [first, ReadReq { len: 1024, ..first }];
        let a = Completion { id: 0, res: 512 };
        let b = Completion { id: 1, res: 1024 };
        assert!(verify(&wave, &[b, a]).is_ok());
        assert!(verify(&wave, &[a]).is_err());
        assert!(verify(&wave, &[a, a]).is_err());
        assert!(verify(&wave, &[a, Completion { id: 2, ..b }]).is_err());
        assert!(verify(&wave, &[a, Completion { res: 512, ..b }]).is_err());
        assert!(matches!(
            verify(&wave, &[a, Completion { res: -9, ..b }]),
            Err(Error::Io { errno: 9, .. })
        ));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn repeated_idle_dispatch_and_busy_rejection() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for rings in [4, 8, 16] {
            let pool = match UringReadPool::new(root, rings, 128, PAGE_SIZE, true) {
                Err(Error::Io {
                    errno: 1 | 38,
                    context: "io_uring_setup",
                }) => return,
                other => other.unwrap(),
            };
            let coordinator = pool.acquire().unwrap();
            assert!(matches!(
                pool.register_read_files(&[]),
                Err(Error::Io { errno: 16, .. })
            ));
            let mut times = [0u128; 256];
            for sample in &mut times {
                let start = std::time::Instant::now();
                let mut jobs = [const { Job::Idle }; MAX_RINGS];
                let stats = pool.dispatch(&coordinator, &mut jobs).unwrap();
                *sample = start.elapsed().as_nanos();
                assert_eq!(stats, IoStats::default());
            }
            times.sort_unstable();
            eprintln!(
                "{rings} rings, pinned={}, idle dispatch round trip (ns): median={} p95={}",
                pool.buffers_registered(),
                times[128],
                times[243]
            );
        }
    }

    #[test]
    fn epoch_wraps_with_waiters() {
        let e = Epoch(AtomicU32::new(u32::MAX));
        e.publish(0);
        assert_eq!(e.wait(u32::MAX - 1, 0), 0);
    }
}
