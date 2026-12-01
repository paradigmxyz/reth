//! Helper for shutdown signals

use futures_util::FutureExt;
use reth_concurrency::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, PoisonError,
};
use std::{
    future::Future,
    pin::Pin,
    task::{ready, Context, Poll, Waker},
};

/// A Future that resolves when the shutdown event has been fired.
#[derive(Debug)]
pub struct GracefulShutdown {
    shutdown: Shutdown,
    guard: Option<GracefulShutdownGuard>,
}

impl GracefulShutdown {
    pub(crate) const fn new(shutdown: Shutdown, guard: GracefulShutdownGuard) -> Self {
        Self { shutdown, guard: Some(guard) }
    }

    /// Returns a new shutdown future that ignores the returned [`GracefulShutdownGuard`].
    ///
    /// This just maps the return value of the future to `()`, it does not drop the guard.
    pub fn ignore_guard(self) -> impl Future<Output = ()> + Send + Sync + Unpin + 'static {
        self.map(drop)
    }
}

impl Future for GracefulShutdown {
    type Output = GracefulShutdownGuard;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        ready!(self.shutdown.poll_unpin(cx));
        Poll::Ready(self.get_mut().guard.take().expect("Future polled after completion"))
    }
}

impl Clone for GracefulShutdown {
    fn clone(&self) -> Self {
        Self {
            shutdown: self.shutdown.clone(),
            guard: self.guard.as_ref().map(|g| GracefulShutdownGuard::new(Arc::clone(&g.0))),
        }
    }
}

/// A guard that fires once dropped to signal the [`TaskManager`](crate::TaskManager) that the
/// [`GracefulShutdown`] has completed.
#[derive(Debug)]
#[must_use = "if unused the task will not be gracefully shutdown"]
pub struct GracefulShutdownGuard(Arc<AtomicUsize>);

impl GracefulShutdownGuard {
    pub(crate) fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for GracefulShutdownGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A Future that resolves when the shutdown event has been fired.
///
/// Every task spawned on the runtime polls it before the task itself, so a poll by the task that
/// already registered its waker only reads the fired flag and takes no lock.
#[derive(Debug)]
pub struct Shutdown {
    state: Arc<SignalState>,
    /// The waker this handle registered and its slot in the shared list, once polled.
    registered: Option<(usize, Waker)>,
}

impl Future for Shutdown {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.state.fired.load(Ordering::Acquire) {
            return Poll::Ready(())
        }
        if this.registered.as_ref().is_some_and(|(_, waker)| waker.will_wake(cx.waker())) {
            return Poll::Pending
        }

        let waker = cx.waker().clone();
        let mut wakers = this.state.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = match &this.registered {
            Some((slot, _)) => {
                wakers.slots[*slot] = Some(waker.clone());
                *slot
            }
            None => wakers.insert(waker.clone()),
        };
        drop(wakers);
        this.registered = Some((slot, waker));

        // The signal may have fired before the waker was registered.
        if this.state.fired.load(Ordering::Acquire) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Clone for Shutdown {
    fn clone(&self) -> Self {
        Self { state: Arc::clone(&self.state), registered: None }
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        if let Some((slot, _)) = self.registered.take() {
            self.state.wakers.lock().unwrap_or_else(PoisonError::into_inner).remove(slot);
        }
    }
}

/// Shutdown signal that fires either manually or on drop
#[derive(Debug)]
pub struct Signal(Arc<SignalState>);

impl Signal {
    /// Fire the signal manually.
    pub fn fire(self) {
        drop(self);
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        self.0.fired.store(true, Ordering::Release);
        let mut wakers = self.0.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        for waker in wakers.slots.iter_mut().filter_map(Option::take) {
            waker.wake();
        }
    }
}

/// Create a signal pair that's used to propagate shutdown event
pub fn signal() -> (Signal, Shutdown) {
    let state = Arc::new(SignalState::default());
    (Signal(Arc::clone(&state)), Shutdown { state, registered: None })
}

/// State shared by a [`Signal`] and its [`Shutdown`] handles.
#[derive(Debug, Default)]
struct SignalState {
    fired: AtomicBool,
    wakers: Mutex<Wakers>,
}

/// The wakers of the [`Shutdown`] handles waiting for the signal, by slot.
#[derive(Debug, Default)]
struct Wakers {
    slots: Vec<Option<Waker>>,
    /// Slots of dropped handles, reused by new ones.
    free: Vec<usize>,
}

impl Wakers {
    fn insert(&mut self, waker: Waker) -> usize {
        if let Some(slot) = self.free.pop() {
            self.slots[slot] = Some(waker);
            slot
        } else {
            self.slots.push(Some(waker));
            self.slots.len() - 1
        }
    }

    fn remove(&mut self, slot: usize) {
        self.slots[slot] = None;
        self.free.push(slot);
    }
}

// These tests exercise native Tokio tasks and OS-thread shutdown, not logical workers.
#[cfg(all(test, not(all(feature = "fuzz", dst))))]
mod tests {
    use super::*;
    use futures_util::future::join_all;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread")]
    async fn test_shutdown() {
        let (_signal, _shutdown) = signal();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_drop_signal() {
        let (signal, shutdown) = signal();

        tokio::task::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(signal)
        });

        shutdown.await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_shutdowns() {
        let (signal, shutdown) = signal();

        let mut tasks = Vec::with_capacity(100);
        for _ in 0..100 {
            let shutdown = shutdown.clone();
            let task = tokio::task::spawn(async move {
                shutdown.await;
            });
            tasks.push(task);
        }

        drop(signal);

        join_all(tasks).await;
    }

    /// Counts how often it was woken.
    #[derive(Default)]
    struct CountWaker(AtomicUsize);

    impl std::task::Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn test_shutdown_wakes_latest_waker() {
        let (signal, mut shutdown) = signal();
        let (first, second) = (Arc::new(CountWaker::default()), Arc::new(CountWaker::default()));
        let second_waker = Waker::from(Arc::clone(&second));

        assert!(shutdown
            .poll_unpin(&mut Context::from_waker(&Waker::from(Arc::clone(&first))))
            .is_pending());
        // A task polled with a new waker replaces the one it registered.
        assert!(shutdown.poll_unpin(&mut Context::from_waker(&second_waker)).is_pending());
        signal.fire();

        assert_eq!((first.0.load(Ordering::SeqCst), second.0.load(Ordering::SeqCst)), (0, 1));
        assert!(shutdown.poll_unpin(&mut Context::from_waker(&second_waker)).is_ready());
    }

    #[test]
    fn test_dropped_shutdown_frees_its_slot() {
        let (_signal, shutdown) = signal();
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        for _ in 0..3 {
            let mut handle = shutdown.clone();
            assert!(handle.poll_unpin(&mut cx).is_pending());
        }
        let wakers = shutdown.state.wakers.lock().unwrap();
        assert_eq!((wakers.slots.len(), wakers.free.as_slice()), (1, [0].as_slice()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_drop_signal_from_thread() {
        let (signal, shutdown) = signal();

        let _thread = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            drop(signal)
        });

        shutdown.await;
    }
}
