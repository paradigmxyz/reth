//! Private virtual-time driver around Shuttle's scheduler.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "Native TLS shares scheduler state across logical tasks; native locks only hand work and results across the runner boundary."
)]

use crate::sync::{thread::ThreadCompletion, time::Instant};
use alloy_primitives::map::HashMap;
use shuttle::{
    scheduler::{RandomScheduler, RoundRobinScheduler, Schedule, Scheduler, Task, TaskId},
    sync::{self, Condvar},
    thread, Config, FailurePersistence, MaxSteps, Runner,
};
use std::{
    cell::RefCell,
    mem,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    rc::Rc,
    sync::{Arc, Mutex},
    thread_local,
};

#[cfg(feature = "async")]
use futures_util::future::{BoxFuture, Shared};
#[cfg(feature = "async")]
use shuttle_tokio::task::AbortHandle;
#[cfg(feature = "async")]
use std::task::Waker;

// Provider and EVM workloads need more than Shuttle's 60 KiB default coroutine stack.
const DEFAULT_STACK_SIZE: usize = 8 * 1024 * 1024;

// Native TLS is shared by Shuttle's logical tasks but isolated between host threads. ResetClock
// drops the execution's timers and pool waiters after the runner finishes, including on unwind.
thread_local! {
    static CLOCK: RefCell<Option<Rc<RefCell<Clock>>>> = const { RefCell::new(None) };
}

/// A private notification token, independent of the caller's public thread park token.
#[derive(Clone, Debug)]
pub(super) struct Waiter {
    id: thread::ThreadId,
    // No user callbacks touch this flag; unrelated logical-task unwinding can poison Shuttle's
    // native mutex, so private notification operations recover its still-valid boolean.
    state: Arc<(sync::Mutex<bool>, Condvar)>,
}

impl Waiter {
    pub(super) fn new() -> Self {
        Self {
            id: thread::current().id(),
            state: Arc::new((sync::Mutex::new(false), Condvar::new())),
        }
    }

    pub(super) const fn id(&self) -> thread::ThreadId {
        self.id
    }

    pub(super) fn wait(&self) {
        let (notified, ready) = &*self.state;
        let mut notified = notified.lock().unwrap_or_else(|error| error.into_inner());
        while !*notified {
            notified = ready.wait(notified).unwrap_or_else(|error| error.into_inner());
        }
        *notified = false;
    }

    pub(super) fn notify(&self) {
        let (notified, ready) = &*self.state;
        *notified.lock().unwrap_or_else(|error| error.into_inner()) = true;
        ready.notify_one();
    }
}

#[derive(Debug)]
pub(crate) struct Timer {
    id: u64,
    // An elapsed timer can outlive its execution, whose numeric IDs start over on the next run.
    clock: Arc<()>,
}

impl Timer {
    pub(super) fn new(deadline: Instant, waiter: Waiter) -> Self {
        Self::register(deadline, TimerNotification::Blocking(waiter))
    }

    fn register(deadline: Instant, notification: TimerNotification) -> Self {
        let (timer, driver) = with_clock(|clock| {
            assert!(
                !clock.stopped,
                "simulated work used a timer after Runtime::run finished draining its tasks"
            );
            let id = clock.next_timer;
            clock.next_timer += 1;
            clock.timers.push(TimerEntry { id, deadline, notification });
            (Self { id, clock: clock.identity.clone() }, clock.driver.clone())
        });
        if let Some(driver) = driver {
            driver.unpark();
        }
        timer
    }

    #[cfg(feature = "async")]
    pub(crate) fn new_async(deadline: Instant, waker: Waker) -> Self {
        Self::register(deadline, TimerNotification::Async(waker))
    }

    #[cfg(feature = "async")]
    pub(crate) fn set_waker(&self, waker: Waker) {
        // Drop the previous waker outside the clock borrow: RawWaker callbacks may reenter it.
        let mut notification = TimerNotification::Async(waker);
        self.with_clock(|clock| {
            if let Some(timer) = clock.timers.iter_mut().find(|timer| timer.id == self.id) {
                std::mem::swap(&mut timer.notification, &mut notification);
            }
        });
        drop(notification);
    }

    fn with_clock<T>(&self, f: impl FnOnce(&mut Clock) -> T) -> Option<T> {
        // Elapsed timers may be dropped after their execution or the host thread's TLS is gone.
        CLOCK
            .try_with(|slot| {
                let clock = slot.borrow().as_ref()?.clone();
                let mut clock = clock.borrow_mut();
                Arc::ptr_eq(&self.clock, &clock.identity).then(|| f(&mut clock))
            })
            .unwrap_or_default()
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let removed = self.with_clock(|clock| {
            clock
                .timers
                .iter()
                .position(|timer| timer.id == self.id)
                .map(|index| clock.timers.remove(index))
        });
        drop(removed);
    }
}

#[derive(Default)]
struct Clock {
    identity: Arc<()>,
    now: i128,
    timers: Vec<TimerEntry>,
    next_timer: u64,
    driver: Option<thread::Thread>,
    stopped: bool,
    crash: Option<(u64, fn() -> !)>,
    threads: Vec<Arc<ThreadCompletion>>,
    // Notifications may yield, so concurrent explicit advance batches must each hold a freeze.
    waking_timers: usize,
    #[cfg(feature = "async-test")]
    time_paused: bool,
    #[cfg(feature = "async")]
    async_tasks: Vec<AsyncTask>,
    #[cfg(feature = "async")]
    async_stopping: bool,
    pools: HashMap<usize, Slots>,
    // Construct before user tasks: Shuttle's lazy-static Once can spuriously poison on unwind.
    rendezvous_selection: Rc<super::Mutex<()>>,
}

// Slot metadata is shared by every logical task in this execution, not by retained pool handles.
// Borrows never span a scheduler operation or user callback.
pub(super) struct Slots {
    pub(super) occupied: Vec<bool>,
    pub(super) waiters: Vec<Waiter>,
}

struct TimerEntry {
    id: u64,
    deadline: Instant,
    notification: TimerNotification,
}

enum TimerNotification {
    Blocking(Waiter),
    #[cfg(feature = "async")]
    Async(Waker),
}

impl TimerNotification {
    fn notify(self) {
        match self {
            Self::Blocking(waiter) => waiter.notify(),
            #[cfg(feature = "async")]
            Self::Async(waker) => waker.wake(),
        }
    }
}

struct DriverState {
    stopped: bool,
    pending: bool,
    ready: Vec<TimerNotification>,
}

struct ClockScheduler {
    scheduler: Box<dyn Scheduler>,
    clock: Rc<RefCell<Clock>>,
}

impl Scheduler for ClockScheduler {
    fn new_execution(&mut self) -> Option<Schedule> {
        self.scheduler.new_execution()
    }

    fn next_task(
        &mut self,
        tasks: &[&Task],
        current: Option<TaskId>,
        yielding: bool,
    ) -> Option<TaskId> {
        let mut clock = self.clock.borrow_mut();
        if let Some((remaining, terminate)) = &mut clock.crash {
            if *remaining == 0 {
                let terminate = *terminate;
                drop(clock);
                terminate();
            }
            *remaining -= 1;
        }

        // Shuttle includes spuriously wakeable parked tasks in its candidates.
        // Blocking executor waits wake only through their registered notifications.
        let runnable: Vec<_> = tasks.iter().copied().filter(|task| task.runnable()).collect();
        assert!(!runnable.is_empty(), "simulated workload deadlocked without a pending timer");
        let tasks = &runnable;
        if clock.waking_timers == 0 &&
            tasks.len() == 1 &&
            clock
                .driver
                .as_ref()
                .is_some_and(|driver| usize::from(driver.id()) == usize::from(tasks[0].id())) &&
            let Some(deadline) = clock.timers.iter().map(|timer| timer.deadline).min()
        {
            clock.now = clock.now.max(deadline.0);
        }
        drop(clock);
        self.scheduler.next_task(tasks, current, yielding)
    }

    fn next_u64(&mut self) -> u64 {
        self.scheduler.next_u64()
    }
}

/// Runs the highest-priority task, demoting the running one at random points.
///
/// Uniform choices let a short task finish long before a longer one reaches a late race window.
/// Here one demotion is enough to run other tasks to completion inside that window. Shuttle's PCT
/// scheduler needs earlier executions to place its demotions, while a [`Runtime`] has only one.
///
/// [`Runtime`]: crate::sync::Runtime
struct PriorityScheduler {
    random: RandomScheduler,
    priorities: HashMap<usize, u64>,
    // The next demoted task goes below every other one.
    lowest: u64,
    // Mean number of contended choices between demotions.
    interval: u64,
}

impl PriorityScheduler {
    fn new(seed: u64) -> Self {
        let mut random = RandomScheduler::new_from_seed(seed, 1);
        let interval = 4 << (random.next_u64() % 8);
        Self { random, priorities: HashMap::default(), lowest: 1 << 63, interval }
    }
}

impl Scheduler for PriorityScheduler {
    fn new_execution(&mut self) -> Option<Schedule> {
        self.random.new_execution()
    }

    fn next_task(
        &mut self,
        tasks: &[&Task],
        current: Option<TaskId>,
        yielding: bool,
    ) -> Option<TaskId> {
        for task in tasks {
            self.priorities
                .entry(task.id().into())
                .or_insert_with(|| self.random.next_u64() | 1 << 63);
        }
        // A task that yields waits for another one, so it must not keep running.
        if tasks.len() > 1 &&
            let Some(current) = current &&
            (yielding || self.random.next_u64().is_multiple_of(self.interval))
        {
            self.lowest -= 1;
            self.priorities.insert(current.into(), self.lowest);
        }
        tasks.iter().map(|task| task.id()).max_by_key(|id| self.priorities[&usize::from(*id)])
    }

    fn next_u64(&mut self) -> u64 {
        self.random.next_u64()
    }
}

struct ResetClock;

impl Drop for ResetClock {
    fn drop(&mut self) {
        CLOCK.with(|slot| slot.replace(None));
    }
}

pub(crate) fn now() -> i128 {
    with_clock(|clock| clock.now)
}

/// How a simulation picks the next task.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Scheduling {
    #[default]
    RoundRobin,
    Random(u64),
    Priority(u64),
}

pub(crate) fn run<F, T>(scheduling: Scheduling, work: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let clock = Rc::new(RefCell::new(Clock::default()));
    CLOCK.with(|slot| {
        assert!(slot.borrow().is_none(), "Runtime::run cannot be nested");
        slot.replace(Some(clock.clone()));
    });
    let reset = ResetClock;
    let work = Mutex::new(Some(work));
    let result = Arc::new(Mutex::new(None));
    let output = result.clone();
    let scheduler = ClockScheduler {
        scheduler: match scheduling {
            Scheduling::RoundRobin => Box::new(RoundRobinScheduler::new(1)),
            Scheduling::Random(seed) => Box::new(RandomScheduler::new_from_seed(seed, 1)),
            Scheduling::Priority(seed) => Box::new(PriorityScheduler::new(seed)),
        },
        clock,
    };
    let mut config = Config::default();
    config.stack_size = DEFAULT_STACK_SIZE;
    // Replay with the same workload and scheduler seed rather than cloning and
    // printing Shuttle's entire retained schedule on failure. Shuttle still records every step.
    config.failure_persistence = FailurePersistence::None;
    // Runtime workloads are not bounded-size Shuttle tests.
    config.max_steps = MaxSteps::None;
    Runner::new(scheduler, config).run(move || {
        let driver = thread::spawn(drive_clock);
        let work = work.lock().expect("work holder is not poisoned").take().expect("one execution");
        let value = work();
        loop {
            #[cfg(feature = "async")]
            shuttle::future::block_on(shutdown_async_tasks());
            let threads = with_clock(|clock| std::mem::take(&mut clock.threads));
            if threads.is_empty() {
                break;
            }
            for thread in threads {
                thread.wait();
            }
            // Thread and task-local destructors may spawn more work of either kind.
        }
        with_clock(|clock| {
            assert!(
                clock.timers.is_empty(),
                "Runtime::run finished draining its tasks with pending timers"
            );
            clock.stopped = true;
        });
        driver.thread().unpark();
        driver.join().expect("virtual clock driver panicked");
        *output.lock().expect("output holder is not poisoned") = Some(value);
    });
    drop(reset);
    result.lock().expect("output holder is not poisoned").take().expect("execution completed")
}

pub(super) fn arm_crash(steps: u64, terminate: fn() -> !) {
    with_clock(|clock| {
        assert!(clock.crash.is_none(), "a crash is already scheduled");
        clock.crash = Some((steps, terminate));
    });
}

fn with_clock<T>(f: impl FnOnce(&mut Clock) -> T) -> T {
    CLOCK.with(|slot| {
        let clock =
            slot.borrow().as_ref().expect("simulated primitives require Runtime::run").clone();
        f(&mut clock.borrow_mut())
    })
}

fn drive_clock() {
    with_clock(|clock| clock.driver = Some(thread::current()));
    loop {
        let state = with_clock(|clock| {
            let ready = clock.take_due_timers();
            DriverState { stopped: clock.stopped, pending: !clock.timers.is_empty(), ready }
        });
        notify_timers(state.ready);
        if state.stopped {
            return;
        }
        if state.pending {
            thread::yield_now();
        } else {
            thread::park();
        }
    }
}

/// Borrows this execution's capacity and waiters for a process-reusable pool identity.
pub(super) fn with_pool_slots<T>(id: usize, threads: usize, f: impl FnOnce(&mut Slots) -> T) -> T {
    with_clock(|clock| {
        f(clock
            .pools
            .entry(id)
            .or_insert_with(|| Slots { occupied: vec![false; threads], waiters: Vec::new() }))
    })
}

/// Clones the execution's arbiter before locking so no clock borrow spans a scheduling point.
pub(super) fn rendezvous_selection() -> Rc<super::Mutex<()>> {
    with_clock(|clock| clock.rendezvous_selection.clone())
}

impl Clock {
    fn take_due_timers(&mut self) -> Vec<TimerNotification> {
        let now = self.now;
        let ready = self
            .timers
            .extract_if(.., |timer| timer.deadline.0 <= now)
            .map(|timer| timer.notification)
            .collect::<Vec<_>>();
        // A notification can schedule before its waiter is runnable. Freeze auto-advancement
        // until this entire batch has been delivered, including across reentrant clock access.
        self.waking_timers += 1;
        ready
    }
}

fn notify_timers(ready: Vec<TimerNotification>) {
    // Release this batch's freeze even if a user waker panics.
    let _guard = TimerWakeGuard;
    let mut panics = Vec::new();
    for notification in ready {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| notification.notify())) {
            panics.push(panic);
        }
    }
    // Dispose of secondary payloads before resuming the first panic: their destructors can panic.
    let mut panics = panics.into_iter();
    let first_panic = panics.next();
    for panic in panics {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
            // Dropping this new payload could recurse into another destructor panic.
            mem::forget(panic);
        }
    }
    if let Some(panic) = first_panic {
        resume_unwind(panic);
    }
}

struct TimerWakeGuard;

impl Drop for TimerWakeGuard {
    fn drop(&mut self) {
        with_clock(|clock| clock.waking_timers -= 1);
    }
}

#[cfg(feature = "async-test")]
pub(crate) fn set_start_paused(paused: bool) {
    with_clock(|clock| clock.time_paused = paused);
}

#[cfg(feature = "async-test")]
pub(crate) fn pause_time() {
    with_clock(|clock| {
        assert!(!clock.time_paused, "time is already frozen");
        clock.time_paused = true;
    });
}

#[cfg(feature = "async-test")]
pub(crate) fn advance_time(duration: std::time::Duration) {
    let ready = with_clock(|clock| {
        assert!(clock.time_paused, "time is not frozen");
        assert!(!clock.stopped, "cannot advance time after the workload returned");
        clock.now = clock
            .now
            .checked_add(duration.as_nanos() as i128)
            .expect("overflow when advancing virtual time");
        clock.take_due_timers()
    });
    // RawWaker callbacks and blocking notifications may access the clock or yield. Never
    // invoke either while holding the clock's RefCell borrow.
    notify_timers(ready);
}

/// Reports whether this host thread has an active reth deterministic execution.
pub(crate) fn is_running() -> bool {
    CLOCK.try_with(|slot| slot.borrow().is_some()).unwrap_or(false)
}

#[cfg(feature = "async")]
struct AsyncTask {
    abort: AbortHandle,
    completion: Shared<BoxFuture<'static, ()>>,
}

#[cfg(feature = "async")]
pub(crate) fn async_shutting_down() -> bool {
    with_clock(|clock| clock.async_stopping)
}

#[cfg(feature = "async")]
pub(crate) fn register_async_task(abort: AbortHandle, completion: Shared<BoxFuture<'static, ()>>) {
    // Do not retain every completed task for the lifetime of a long workload.
    // Dropping their results may run user code, so release them after the clock borrow.
    let completed = with_clock(|clock| {
        let completed =
            clock.async_tasks.extract_if(.., |task| task.abort.is_finished()).collect::<Vec<_>>();
        clock.async_tasks.push(AsyncTask { abort, completion });
        completed
    });
    drop(completed);
}

#[cfg(feature = "async")]
async fn shutdown_async_tasks() {
    with_clock(|clock| clock.async_stopping = true);
    loop {
        let tasks = with_clock(|clock| std::mem::take(&mut clock.async_tasks));
        if tasks.is_empty() {
            break;
        }
        for task in &tasks {
            if !task.abort.is_finished() {
                task.abort.abort();
            }
        }
        for task in tasks {
            // Await Shuttle's actual join, which publishes only after dropping the
            // future and task locals. Polling is_finished in a yield loop would keep
            // this task runnable and prevent virtual time advancing for blocking jobs.
            task.completion.await;
        }
        // Future, result and task-local destructors may have registered new tasks.
    }
}

/// Retains actual termination independently of whether the caller keeps its join handle.
pub(super) fn register_thread(thread: Arc<ThreadCompletion>) {
    with_clock(|clock| {
        clock.threads.retain(|thread| !thread.is_complete());
        clock.threads.push(thread);
    });
}
