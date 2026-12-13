//! Execution callbacks for the optional `RocksDB` environment. Handles are owned
//! by C++ and must all be destroyed inside the Runtime that created the DB.

use reth_concurrency::sync::{
    thread::{self, JoinHandle},
    time::{Duration, UNIX_EPOCH},
    Condvar, Mutex, MutexGuard,
};
use rocksdb::{Env, Options};
use std::{ffi::c_void, sync::Arc};

type Handle = *mut c_void;
type Job = unsafe extern "C" fn(Handle);

// Matches rocksdb/execution.h. The table is immutable and shared, never the handles.
#[repr(C)]
struct Execution {
    spawn: unsafe extern "C" fn(Job, Handle) -> Handle,
    join: unsafe extern "C" fn(Handle),
    detach: unsafe extern "C" fn(Handle),
    thread_id: extern "C" fn() -> u64,
    now_micros: extern "C" fn() -> u64,
    sleep_micros: extern "C" fn(i32),
    new_mutex: extern "C" fn() -> Handle,
    delete_mutex: unsafe extern "C" fn(Handle),
    lock: unsafe extern "C" fn(Handle),
    unlock: unsafe extern "C" fn(Handle),
    new_cond: extern "C" fn() -> Handle,
    delete_cond: unsafe extern "C" fn(Handle),
    wait: unsafe extern "C" fn(Handle, Handle, u64) -> i32,
    signal: unsafe extern "C" fn(Handle, i32),
}

unsafe extern "C" {
    fn rocksdb_create_execution_env(callbacks: *const Execution) -> Handle;
}

pub(super) fn configure(options: &mut Options) {
    if thread::current_simulated_id().is_none() {
        return;
    }
    static CALLBACKS: Execution = Execution {
        spawn,
        join,
        detach,
        thread_id,
        now_micros,
        sleep_micros,
        new_mutex,
        delete_mutex,
        lock,
        unlock,
        new_cond,
        delete_cond,
        wait,
        signal,
    };
    // SAFETY: the factory returns a new owned rocksdb_env_t. Options retains it
    // through DB close, and the callbacks live for the whole process.
    let env = unsafe { Env::from_raw(rocksdb_create_execution_env(&raw const CALLBACKS).cast()) };
    options.set_env(&env);
}

unsafe extern "C" fn spawn(job: Job, arg: Handle) -> Handle {
    let address = arg.expose_provenance();
    let handle = thread::spawn(move || {
        #[cfg(test)]
        tests::record(tests::Event::Worker);
        // SAFETY: RocksDB transfers this argument to one invocation on a worker.
        unsafe { job(std::ptr::with_exposed_provenance_mut(address)) }
    });
    Box::into_raw(Box::new(handle)).cast()
}

unsafe extern "C" fn join(handle: Handle) {
    // SAFETY: each handle from spawn is consumed exactly once by join or detach.
    let worker = unsafe { Box::from_raw(handle.cast::<JoinHandle<()>>()) };
    assert!(worker.join().is_ok(), "RocksDB worker failed");
}

unsafe extern "C" fn detach(handle: Handle) {
    // SAFETY: same ownership transfer as join. Runtime drains detached workers.
    drop(unsafe { Box::from_raw(handle.cast::<JoinHandle<()>>()) });
}

extern "C" fn thread_id() -> u64 {
    thread::current_simulated_id().unwrap_or_default() as u64
}

extern "C" fn now_micros() -> u64 {
    // RocksDB reserves zero timestamps for unknown file creation times.
    const ORIGIN: u64 = 1_700_000_000_000_000;
    let elapsed = UNIX_EPOCH.elapsed().unwrap_or_default().as_micros();
    ORIGIN.saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX))
}

extern "C" fn sleep_micros(us: i32) {
    thread::sleep(Duration::from_micros(us.max(0) as u64));
}

// Model logical ownership explicitly: no Rust guard or borrowed reference to
// the caller's stack crosses the C ABI. The internal guard also makes releasing
// ownership and registering a condition waiter atomic with respect to lock().
#[derive(Default)]
struct Lock {
    held: Mutex<bool>,
    available: Condvar,
}

impl Lock {
    fn state(&self) -> MutexGuard<'_, bool> {
        self.held.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn acquire(&self, guard: MutexGuard<'_, bool>) {
        let mut held =
            self.available.wait_while(guard, |held| *held).unwrap_or_else(|err| err.into_inner());
        *held = true;
    }

    fn release(&self) -> MutexGuard<'_, bool> {
        let mut held = self.state();
        assert!(*held);
        *held = false;
        self.available.notify_one();
        held
    }
}

extern "C" fn new_mutex() -> Handle {
    Box::into_raw(Box::new(Arc::new(Lock::default()))).cast()
}

unsafe extern "C" fn delete_mutex(ptr: Handle) {
    // SAFETY: RocksDB destroys the handle once after the final release.
    drop(unsafe { Box::from_raw(ptr.cast::<Arc<Lock>>()) });
}

unsafe extern "C" fn lock(ptr: Handle) {
    // SAFETY: the mutex remains live until the caller releases ownership.
    let mutex = unsafe { &*ptr.cast::<Arc<Lock>>() };
    mutex.acquire(mutex.state());
}

unsafe extern "C" fn unlock(ptr: Handle) {
    // SAFETY: retain the lock across release, which can resume a task that destroys it.
    let mutex = unsafe { Arc::clone(&*ptr.cast::<Arc<Lock>>()) };
    drop(mutex.release());
}

extern "C" fn new_cond() -> Handle {
    Box::into_raw(Box::new(Arc::new(Condvar::new()))).cast()
}

unsafe extern "C" fn delete_cond(ptr: Handle) {
    // SAFETY: RocksDB destroys the handle once after the final wait.
    drop(unsafe { Box::from_raw(ptr.cast::<Arc<Condvar>>()) });
}

unsafe extern "C" fn wait(cond: Handle, ptr: Handle, deadline: u64) -> i32 {
    // SAFETY: both handles are live for the duration of a wait.
    let mutex = unsafe { &*ptr.cast::<Arc<Lock>>() };
    let cv = unsafe { &*cond.cast::<Arc<Condvar>>() };
    #[cfg(test)]
    tests::record(tests::Event::Wait);
    let guard = mutex.release();
    let (guard, timed_out) = if deadline == u64::MAX {
        (cv.wait(guard).unwrap_or_else(|err| err.into_inner()), false)
    } else {
        let duration = Duration::from_micros(deadline.saturating_sub(now_micros()));
        let (guard, result) =
            cv.wait_timeout(guard, duration).unwrap_or_else(|err| err.into_inner());
        (guard, result.timed_out())
    };
    mutex.acquire(guard);
    #[cfg(test)]
    tests::record(if timed_out { tests::Event::Timeout } else { tests::Event::Wake });
    i32::from(timed_out)
}

unsafe extern "C" fn signal(cond: Handle, all: i32) {
    // SAFETY: retain the condition across wakeups, as for unlock.
    let cv = unsafe { Arc::clone(&*cond.cast::<Arc<Condvar>>()) };
    if all == 0 {
        cv.notify_one();
    } else {
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_concurrency::Runtime;
    use rocksdb::{statistics::Ticker, WriteBufferManager, DB};
    use std::cell::RefCell;
    use tempfile::TempDir;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Event {
        Worker,
        Wait,
        Wake,
        Timeout,
    }

    // A trace local to the host thread spans all logical tasks of one execution.
    std::thread_local! {
        static TRACE: RefCell<Option<Vec<(Event, u64, u64)>>> = const { RefCell::new(None) };
    }

    pub(super) fn record(event: Event) {
        TRACE.with_borrow_mut(|trace| {
            if let Some(trace) = trace {
                trace.push((event, thread_id(), now_micros()));
            }
        });
    }

    fn replay() -> Vec<(Event, u64, u64)> {
        Runtime::new().run(|| {
            TRACE.set(Some(Vec::new()));
            let dir = TempDir::new().unwrap();
            let mut options = Options::default();
            configure(&mut options);
            options.create_if_missing(true);
            options.enable_statistics();
            options.set_write_buffer_size(64 * 1024);
            let manager = WriteBufferManager::new_write_buffer_manager(128 * 1024, true);
            options.set_write_buffer_manager(&manager);
            options.set_level_zero_file_num_compaction_trigger(2);
            options.set_max_background_jobs(4);
            let db = Arc::new(DB::open(&options, dir.path()).unwrap());
            let writer = Arc::clone(&db);
            let other = thread::spawn(move || {
                for i in 0..12u8 {
                    writer.put([i], vec![i; 48 * 1024]).unwrap();
                }
            });
            for i in 0..12u8 {
                db.put([i + 12], vec![i; 48 * 1024]).unwrap();
            }
            other.join().unwrap();

            db.flush().unwrap();
            db.compact_range(None::<&[u8]>, None::<&[u8]>);
            assert!(options.get_ticker_count(Ticker::FlushWriteBytes) > 0);
            assert!(options.get_ticker_count(Ticker::CompactWriteBytes) > 0);
            let stalls = db.property_value("rocksdb.db-write-stall-stats").unwrap().unwrap();
            let count = stalls
                .trim()
                .strip_prefix("Write Stall (count): write-buffer-manager-limit-stops: ")
                .unwrap()
                .parse::<u64>()
                .unwrap();
            assert!(count > 0);
            // Cross the periodic LOG flush deadline without sleeping on the host.
            thread::sleep(Duration::from_secs(11));
            drop(db);
            let reopened = DB::open(&options, dir.path()).unwrap();
            for i in 0..24u8 {
                assert_eq!(reopened.get([i]).unwrap().unwrap(), vec![i % 12; 48 * 1024]);
            }
            drop(reopened);
            TRACE.take().unwrap()
        })
    }

    #[test]
    fn rocksdb_dst_replay_background_work() {
        let first = replay();
        assert!(first.iter().filter(|event| event.0 == Event::Worker).count() > 2);
        assert!(first.iter().any(|event| event.0 == Event::Timeout));
        assert!(first.iter().any(|event| event.0 == Event::Wake));
        assert_eq!(first, replay());
    }
}
