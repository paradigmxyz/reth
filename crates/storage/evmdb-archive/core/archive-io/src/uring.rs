//! Linux x86_64 io_uring, single-issuer and synchronous at the batch boundary.
//! The queue never has outstanding work on a successful return. Polling and
//! submission share a thread; no background task owns the caller's buffers.
use crate::engine::validate;
use crate::{Completion, FileSlot, IoEngine, IoOp, IoOpKind, IoStats, MAX_FILES, PreadIo};
use archive_primitives::{Error, PAGE_SIZE, Result};
use core::ffi::c_void;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicU32, Ordering};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;
const SYS_IO_URING_SETUP: usize = 425;
const SYS_IO_URING_ENTER: usize = 426;
const SYS_IO_URING_REGISTER: usize = 427;

const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
const MAP_SHARED: usize = 0x01;
const MAP_POPULATE: usize = 0x08000;

const IORING_SETUP_CLAMP: u32 = 1 << 4;
const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;
const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;

const IORING_ENTER_GETEVENTS: u32 = 1 << 0;

const IORING_REGISTER_BUFFERS: u32 = 0;
const IORING_UNREGISTER_BUFFERS: u32 = 1;
const IORING_REGISTER_FILES_UPDATE: u32 = 6;
const IORING_REGISTER_FILES: u32 = 2;
const IORING_UNREGISTER_FILES: u32 = 3;

const IORING_OFF_SQ_RING: u64 = 0;
const IORING_OFF_CQ_RING: u64 = 0x0800_0000;
const IORING_OFF_SQES: u64 = 0x1000_0000;

const IORING_OP_FSYNC: u8 = 3;
const IORING_OP_READ_FIXED: u8 = 4;
const IORING_OP_WRITE_FIXED: u8 = 5;
const IORING_OP_READ: u8 = 22;
const IORING_OP_WRITE: u8 = 23;

const IOSQE_FIXED_FILE: u8 = 1 << 0;
const IORING_FSYNC_DATASYNC: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoSqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoCqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: IoSqringOffsets,
    cq_off: IoCqringOffsets,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoUringSqe {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    fd: i32,
    off_or_addr2: u64,
    addr: u64,
    len: u32,
    op_flags: u32,
    user_data: u64,
    buf_index: u16,
    personality: u16,
    splice_fd_in: i32,
    addr3: u64,
    pad2: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoUringCqe {
    user_data: u64,
    res: i32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[inline(always)]
pub(crate) unsafe fn syscall6(
    num: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> isize {
    let ret: isize;
    // SAFETY: Caller upholds Linux x86_64 syscall ABI invariants.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") num => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    ret
}

#[repr(C)]
struct FilesUpdate {
    offset: u32,
    reserved: u32,
    fds: u64,
}

const _: () = {
    assert!(size_of::<IoUringSqe>() == 64);
    assert!(size_of::<IoUringCqe>() == 16);
    assert!(size_of::<IoUringParams>() == 120);
    assert!(size_of::<FilesUpdate>() == 16);
};

#[derive(Debug, Clone, Copy)]
pub struct UringConfig {
    pub sq_entries: u32,
    pub buf_count: usize,
    pub buf_size: usize,
    /// Set false for filesystems without O_DIRECT (e.g. older tmpfs).
    pub direct_io: bool,
}

impl Default for UringConfig {
    fn default() -> Self {
        Self {
            sq_entries: 256,
            buf_count: 256,
            buf_size: PAGE_SIZE,
            direct_io: true,
        }
    }
}

fn checked(ret: isize, context: &'static str) -> Result<usize> {
    if ret < 0 {
        Err(Error::Io {
            errno: (-ret) as i32,
            context,
        })
    } else {
        Ok(ret as usize)
    }
}

#[derive(Debug)]
struct Mapping {
    base: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(fd: &OwnedFd, len: usize, off: u64) -> Result<Self> {
        // SAFETY: shared kernel ring, extent calculated from setup response.
        let addr = unsafe {
            syscall6(
                SYS_MMAP,
                0,
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_POPULATE,
                fd.as_raw_fd() as usize,
                off as usize,
            )
        };
        let base = checked(addr, "io_uring mmap")? as *mut u8;
        Ok(Self { base, len })
    }

    fn at<T>(&self, offset: u32) -> *mut T {
        debug_assert!(offset as usize + size_of::<T>() <= self.len);
        // SAFETY: callers use kernel-provided offsets into this mapping.
        unsafe { self.base.add(offset as usize).cast() }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: each Mapping exclusively owns one successful mmap.
        unsafe {
            syscall6(SYS_MUNMAP, self.base as usize, self.len, 0, 0, 0, 0);
        }
    }
}

/// Raw pointers and SINGLE_ISSUER intentionally keep this type !Send and !Sync.
#[derive(Debug)]
pub struct UringIo {
    _sq: Mapping,
    _cq: Mapping,
    sqes: Mapping,
    fd: OwnedFd,
    sq_head: *const AtomicU32,
    sq_tail: *const AtomicU32,
    sq_mask: u32,
    sq_array: *mut u32,
    cq_head: *const AtomicU32,
    cq_tail: *const AtomicU32,
    cq_mask: u32,
    cqes: *const IoUringCqe,
    files_registered: bool,
    buffers_registered: bool,
    in_flight: bool,
    io: ManuallyDrop<PreadIo>,
}

impl UringIo {
    pub fn new(root: impl AsRef<Path>, cfg: UringConfig) -> Result<Self> {
        let mut ring = Self::setup(root, cfg)?;
        ring.register_buffers()?;
        Ok(ring)
    }

    // Pools set up every ring before attempting any buffer pins: Linux can
    // charge ring pages themselves against the same RLIMIT_MEMLOCK.
    pub(crate) fn setup(root: impl AsRef<Path>, cfg: UringConfig) -> Result<Self> {
        if !(1..=256).contains(&cfg.sq_entries) || !(1..=256).contains(&cfg.buf_count) {
            return Err(Error::InvalidConfig(
                "io_uring requires 1..=256 entries and buffers",
            ));
        }
        let io = PreadIo::new(root, cfg.buf_count, cfg.buf_size, cfg.direct_io)?;
        let mut p = IoUringParams {
            flags: IORING_SETUP_CLAMP
                | IORING_SETUP_SUBMIT_ALL
                | IORING_SETUP_COOP_TASKRUN
                | IORING_SETUP_SINGLE_ISSUER
                | IORING_SETUP_DEFER_TASKRUN,
            ..Default::default()
        };
        let setup = |params: &mut IoUringParams| {
            // SAFETY: setup writes one zero-initialized ABI-compatible params structure.
            unsafe {
                syscall6(
                    SYS_IO_URING_SETUP,
                    cfg.sq_entries as usize,
                    params as *mut _ as usize,
                    0,
                    0,
                    0,
                    0,
                )
            }
        };
        let mut raw = setup(&mut p);
        if raw == -22 {
            // Older kernels reject the modern taskrun flags.
            p = IoUringParams {
                flags: IORING_SETUP_CLAMP,
                ..Default::default()
            };
            raw = setup(&mut p);
        }
        let raw = checked(raw, "io_uring_setup")? as i32;
        // SAFETY: setup returned a new descriptor, not shared with another owner.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let sq = Mapping::new(
            &fd,
            p.sq_off.array as usize + p.sq_entries as usize * size_of::<u32>(),
            IORING_OFF_SQ_RING,
        )?;
        let cq = Mapping::new(
            &fd,
            p.cq_off.cqes as usize + p.cq_entries as usize * size_of::<IoUringCqe>(),
            IORING_OFF_CQ_RING,
        )?;
        let sqes = Mapping::new(
            &fd,
            p.sq_entries as usize * size_of::<IoUringSqe>(),
            IORING_OFF_SQES,
        )?;

        // A table of -1 descriptors is sparse; updates change exactly one slot.
        let empty = [-1i32; MAX_FILES];
        // SAFETY: register copies this array synchronously.
        let result = unsafe {
            syscall6(
                SYS_IO_URING_REGISTER,
                raw as usize,
                IORING_REGISTER_FILES as usize,
                empty.as_ptr() as usize,
                empty.len(),
                0,
                0,
            )
        };
        let files_registered = match result {
            -22 | -9 => false, // EINVAL / EBADF on kernels without sparse tables.
            r => {
                checked(r, "io_uring register files")?;
                true
            }
        };
        Ok(Self {
            sq_head: sq.at(p.sq_off.head),
            sq_tail: sq.at(p.sq_off.tail),
            sq_mask: p.sq_entries - 1,
            sq_array: sq.at(p.sq_off.array),
            cq_head: cq.at(p.cq_off.head),
            cq_tail: cq.at(p.cq_off.tail),
            cq_mask: p.cq_entries - 1,
            cqes: cq.at(p.cq_off.cqes),
            _sq: sq,
            _cq: cq,
            sqes,
            fd,
            files_registered,
            buffers_registered: false,
            in_flight: false,
            io: ManuallyDrop::new(io),
        })
    }

    pub(crate) fn register_buffers(&mut self) -> Result<()> {
        let mut iovs = Vec::with_capacity(self.buf_count());
        for idx in 0..self.buf_count() {
            iovs.push(IoVec {
                iov_base: self.io.pool.slot_mut_ptr(idx as u16).cast(),
                iov_len: self.buf_size(),
            });
        }
        // SAFETY: pool storage is stable until all submissions have been reaped.
        let result = unsafe {
            syscall6(
                SYS_IO_URING_REGISTER,
                self.fd.as_raw_fd() as usize,
                IORING_REGISTER_BUFFERS as usize,
                iovs.as_ptr() as usize,
                iovs.len(),
                0,
                0,
            )
        };
        // RLIMIT_MEMLOCK can be shared across many rings. Only ENOMEM
        // selects ordinary SQEs: they still use the same aligned pool and
        // file flags (including O_DIRECT), not a buffered POSIX backend.
        self.buffers_registered = if result == -12 {
            false
        } else {
            checked(result, "io_uring register buffers")?;
            true
        };
        Ok(())
    }

    /// False when the kernel could not pin the pool (e.g. RLIMIT_MEMLOCK).
    pub fn buffers_registered(&self) -> bool {
        self.buffers_registered
    }
    pub fn files_registered(&self) -> bool {
        self.files_registered
    }

    /// Open an existing file read-only, using the same direct I/O and
    /// fixed-file registration policy as [IoEngine::open_file].
    pub fn open_file_ro(&mut self, name: &str) -> Result<FileSlot> {
        let slot = self.io.open_file_ro(name)?;
        self.register_slot(slot)
    }

    fn register_slot(&mut self, slot: FileSlot) -> Result<FileSlot> {
        let fd = self.io.file(slot)?.as_raw_fd();
        if let Err(e) = self.update(slot, fd) {
            self.io.close_file(slot)?;
            return Err(e);
        }
        Ok(slot)
    }

    fn update(&mut self, slot: FileSlot, fd: i32) -> Result<()> {
        if !self.files_registered {
            return Ok(());
        }
        let update = FilesUpdate {
            offset: u32::from(slot.0),
            reserved: 0,
            fds: (&fd as *const i32) as u64,
        };
        let ring = self.fd.as_raw_fd() as usize;
        // SAFETY: update and its one live descriptor remain valid through this call.
        let res = unsafe {
            syscall6(
                SYS_IO_URING_REGISTER,
                ring,
                IORING_REGISTER_FILES_UPDATE as usize,
                &update as *const _ as usize,
                1,
                0,
                0,
            )
        };
        match res {
            1 => Ok(()),
            -22 => {
                // No requests in flight: abandon fixed files and use each live raw fd.
                // SAFETY: unregister takes no pointer arguments.
                let r = unsafe {
                    syscall6(
                        SYS_IO_URING_REGISTER,
                        ring,
                        IORING_UNREGISTER_FILES as usize,
                        0,
                        0,
                        0,
                        0,
                    )
                };
                checked(r, "io_uring unregister files")?;
                self.files_registered = false;
                Ok(())
            }
            _ => Err(Error::Io {
                errno: if res < 0 { -res as i32 } else { 5 },
                context: "io_uring file update",
            }),
        }
    }

    fn wave(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<()> {
        // SAFETY: single issuer, previous wave drained completely. The kernel
        // owns SQ head, we alone write SQ tail and the free SQE slots.
        let mut tail = unsafe { (*self.sq_tail).load(Ordering::Relaxed) };
        for (i, op) in ops.iter().enumerate() {
            let mut sqe = IoUringSqe {
                // Preserve arbitrary (even duplicate) caller IDs through the index.
                user_data: i as u64,
                ..Default::default()
            };
            if self.files_registered {
                sqe.flags = IOSQE_FIXED_FILE;
                sqe.fd = i32::from(op.file.0);
            } else {
                sqe.fd = self.io.file(op.file)?.as_raw_fd();
            }
            if op.kind == IoOpKind::Fdatasync {
                sqe.opcode = IORING_OP_FSYNC;
                sqe.op_flags = IORING_FSYNC_DATASYNC;
            } else {
                let read = op.kind == IoOpKind::Read;
                sqe.opcode = match (self.buffers_registered, read) {
                    (true, true) => IORING_OP_READ_FIXED,
                    (true, false) => IORING_OP_WRITE_FIXED,
                    (false, true) => IORING_OP_READ,
                    (false, false) => IORING_OP_WRITE,
                };
                sqe.addr = self.io.pool.slot_mut_ptr(op.buf_idx) as u64;
                if self.buffers_registered {
                    sqe.buf_index = op.buf_idx;
                }
                sqe.len = op.len;
                sqe.off_or_addr2 = op.offset;
            }
            let slot = (tail & self.sq_mask) as usize;
            // SAFETY: masked slot indexes the current wave's unused SQE and array.
            unsafe {
                self.sqes.base.cast::<IoUringSqe>().add(slot).write(sqe);
                self.sq_array.add(slot).write(slot as u32);
            }
            tail = tail.wrapping_add(1);
        }
        self.in_flight = true;
        // SAFETY: publish fully initialized SQEs to the kernel.
        unsafe { (*self.sq_tail).store(tail, Ordering::Release) };
        let mut done = 0;
        // Each successful iteration consumes at least one request or completion.
        // Bound interrupted/no-progress attempts too. Never resubmit an SQE
        // already consumed by the kernel during an interrupted enter.
        for _ in 0..2 * ops.len() + 128 {
            // SAFETY: mapped, kernel-written submission head.
            let pending = tail.wrapping_sub(unsafe { (*self.sq_head).load(Ordering::Acquire) });
            let wait = if pending == 0 { ops.len() - done } else { 1 };
            // SAFETY: live ring, no signal mask, requests fit both queues.
            let r = unsafe {
                syscall6(
                    SYS_IO_URING_ENTER,
                    self.fd.as_raw_fd() as usize,
                    pending as usize,
                    wait,
                    IORING_ENTER_GETEVENTS as usize,
                    0,
                    0,
                )
            };
            if r != -4 {
                checked(r, "io_uring_enter")?;
            }
            // SAFETY: CQ tail acquire makes every CQE through that tail visible.
            let (mut head, end) = unsafe {
                (
                    (*self.cq_head).load(Ordering::Relaxed),
                    (*self.cq_tail).load(Ordering::Acquire),
                )
            };
            while head != end && done < ops.len() {
                let slot = (head & self.cq_mask) as usize;
                // SAFETY: initialized CQE not returned to the kernel until release below.
                let cqe = unsafe { self.cqes.add(slot).read() };
                let op = &ops[cqe.user_data as usize];
                out[done] = self.io.finish(op, cqe.res);
                done += 1;
                head = head.wrapping_add(1);
            }
            // SAFETY: hand back only CQEs already copied.
            unsafe { (*self.cq_head).store(head, Ordering::Release) };
            if done == ops.len() {
                self.in_flight = false;
                return Ok(());
            }
        }
        Err(Error::Io {
            errno: 4,
            context: "io_uring wait interrupted repeatedly",
        })
    }
}

impl IoEngine for UringIo {
    fn buf_count(&self) -> usize {
        self.io.buf_count()
    }
    fn buf_size(&self) -> usize {
        self.io.buf_size()
    }
    fn buf(&self, idx: u16) -> &[u8] {
        assert!(!self.in_flight, "ring poisoned by failed enter");
        self.io.buf(idx)
    }
    fn buf_mut(&mut self, idx: u16) -> &mut [u8] {
        assert!(!self.in_flight, "ring poisoned by failed enter");
        self.io.buf_mut(idx)
    }
    fn open_file(&mut self, name: &str, prealloc_bytes: u64) -> Result<FileSlot> {
        let slot = self.io.open_file(name, prealloc_bytes)?;
        self.register_slot(slot)
    }
    fn close_file(&mut self, slot: FileSlot) -> Result<()> {
        self.io.file(slot)?;
        self.update(slot, -1)?;
        self.io.close_file(slot)
    }
    fn remove_file(&mut self, name: &str) -> Result<()> {
        self.io.remove_file(name)
    }
    fn file_len(&self, slot: FileSlot) -> Result<u64> {
        self.io.file_len(slot)
    }
    fn truncate_file(&mut self, slot: FileSlot, new_len: u64) -> Result<()> {
        self.io.truncate_file(slot, new_len)
    }
    fn file_exists(&self, name: &str) -> bool {
        self.io.file_exists(name)
    }
    fn list_files(&self) -> Result<Vec<String>> {
        self.io.list_files()
    }
    fn stats(&self) -> IoStats {
        self.io.stats()
    }
    fn reset_stats(&mut self) {
        self.io.reset_stats()
    }

    fn submit_and_wait(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<usize> {
        if self.in_flight {
            return Err(Error::Io {
                errno: 5,
                context: "ring poisoned by failed enter",
            });
        }
        validate(self, &self.io.files, ops, out, self.io.direct_io)?;
        self.io.stats.batches += u64::from(!ops.is_empty());
        let mut start = 0;
        while start < ops.len() {
            let limit = ops.len().min(start + self.sq_mask as usize + 1);
            let mut used = [0u64; 4];
            let mut end = start;
            for op in &ops[start..limit] {
                // Never DMA into a buffer concurrently with another user of it.
                if op.kind != IoOpKind::Fdatasync {
                    let word = &mut used[op.buf_idx as usize / 64];
                    let bit = 1 << (op.buf_idx % 64);
                    if *word & bit != 0 {
                        break;
                    }
                    *word |= bit;
                }
                end += 1;
            }
            self.wave(&ops[start..end], &mut out[start..end])?;
            start = end;
        }
        Ok(ops.len())
    }
}

impl Drop for UringIo {
    fn drop(&mut self) {
        if self.buffers_registered && !self.in_flight {
            // Release the memlock charge before the next pool starts. Ring
            // teardown on close alone may be deferred to a kernel worker.
            // SAFETY: drained ring, unregister takes no pointer arguments.
            unsafe {
                syscall6(
                    SYS_IO_URING_REGISTER,
                    self.fd.as_raw_fd() as usize,
                    IORING_UNREGISTER_BUFFERS as usize,
                    0,
                    0,
                    0,
                    0,
                );
            }
        }
        // SAFETY: sole take, in Drop. On a fatal enter error the kernel might
        // still DMA after close returns. Quarantine only that allocation rather
        // than allowing the allocator to hand it back to unrelated code.
        let io = unsafe { ManuallyDrop::take(&mut self.io) };
        if self.in_flight {
            core::mem::forget(io.pool);
        }
        // Mapping and OwnedFd drops also clean up partially initialized rings.
    }
}
