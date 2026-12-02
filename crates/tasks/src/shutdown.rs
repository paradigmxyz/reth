//! Helper for shutdown signals

use futures_util::FutureExt;
use reth_concurrency::{
    _async::{
        sync::{AcquireError, OwnedSemaphorePermit, Semaphore},
        task::coop::unconstrained,
    },
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use std::{
    fmt,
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
/// is already waiting with the same waker only reads the semaphore's closed flag and takes no
/// lock, except in `tokio_unstable` builds.
pub struct Shutdown {
    /// Closed when the signal fires. It never holds a permit, so a waiter only wakes on close.
    ///
    /// Every spawned task polls this selected async primitive. Under `fuzz` plus `--cfg dst`,
    /// construct and poll shutdown handles inside the deterministic runtime.
    semaphore: Arc<Semaphore>,
    /// The pending acquire that keeps this handle's waker queued on the semaphore, and that
    /// waker, once polled.
    waiting: Option<(Acquire, Waker)>,
}

/// An acquire of the signal's semaphore, pending until the signal fires.
type Acquire =
    Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send + Sync>>;

impl Future for Shutdown {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.semaphore.is_closed() {
            this.waiting = None;
            return Poll::Ready(())
        }
        // A pending acquire has queued this waker. Under `tokio_unstable`, Tokio's taskdump can
        // return `Pending` from the acquire without queueing it, so the acquire is polled again.
        if !cfg!(tokio_unstable) &&
            this.waiting.as_ref().is_some_and(|(_, waker)| waker.will_wake(cx.waker()))
        {
            return Poll::Pending
        }

        // Queues this handle's waker, or replaces the one it queued. The acquire ignores the coop
        // budget: with the budget spent, Tokio returns `Pending` without queueing the waker, and
        // the shortcut above would then never poll it again.
        let mut acquire = match this.waiting.take() {
            Some((acquire, _)) => acquire,
            None => Box::pin(unconstrained(Arc::clone(&this.semaphore).acquire_owned())),
        };
        if acquire.as_mut().poll(cx).is_ready() {
            // The semaphore never holds a permit, so the acquire only completes once closed.
            return Poll::Ready(())
        }
        this.waiting = Some((acquire, cx.waker().clone()));
        Poll::Pending
    }
}

impl Clone for Shutdown {
    fn clone(&self) -> Self {
        Self { semaphore: Arc::clone(&self.semaphore), waiting: None }
    }
}

impl fmt::Debug for Shutdown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shutdown")
            .field("fired", &self.semaphore.is_closed())
            .field("waiting", &self.waiting.is_some())
            .finish()
    }
}

/// Shutdown signal that fires either manually or on drop
#[derive(Debug)]
pub struct Signal(Arc<Semaphore>);

impl Signal {
    /// Fire the signal manually.
    pub fn fire(self) {
        drop(self);
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        // Wakes every queued handle, after releasing the semaphore's lock.
        self.0.close();
    }
}

/// Create a signal pair that's used to propagate shutdown event
pub fn signal() -> (Signal, Shutdown) {
    let semaphore = Arc::new(Semaphore::new(0));
    (Signal(Arc::clone(&semaphore)), Shutdown { semaphore, waiting: None })
}

// These tests exercise native Tokio tasks and OS-thread shutdown, not logical workers.
#[cfg(all(test, not(all(feature = "fuzz", dst))))]
mod tests {
    use super::*;
    use futures_util::future::join_all;
    use std::time::Duration;

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_shutdown() {
        let (_signal, _shutdown) = signal();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_drop_signal() {
        let (signal, shutdown) = signal();

        reth_concurrency::_async::task::spawn(async move {
            reth_concurrency::_async::time::sleep(Duration::from_millis(500)).await;
            drop(signal)
        });

        shutdown.await;
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_multi_shutdowns() {
        let (signal, shutdown) = signal();

        let mut tasks = Vec::with_capacity(100);
        for _ in 0..100 {
            let shutdown = shutdown.clone();
            let task = reth_concurrency::_async::task::spawn(async move {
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
        // The resolved handle no longer holds the waker.
        assert_eq!(Arc::strong_count(&second), 2);
    }

    /// A handle first polled after its task spent its coop budget still queues its waker, so the
    /// signal wakes the task even when nothing else does.
    #[reth_concurrency::test(flavor = "current_thread")]
    async fn test_shutdown_polled_without_budget_wakes_on_signal() {
        let (signal, mut shutdown) = signal();
        let mut first_poll = true;
        let task = reth_concurrency::_async::spawn(std::future::poll_fn(move |cx| {
            if std::mem::take(&mut first_poll) {
                while std::pin::pin!(reth_concurrency::_async::task::coop::consume_budget())
                    .poll(cx)
                    .is_ready()
                {}
            }
            shutdown.poll_unpin(cx)
        }));
        for _ in 0..4 {
            reth_concurrency::_async::task::yield_now().await;
        }
        assert!(!task.is_finished());

        signal.fire();
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the signal did not wake the task")
            .unwrap();
    }

    /// A dropped handle takes its waker out of the semaphore's queue.
    #[test]
    fn test_dropped_shutdown_releases_its_waker() {
        let (_signal, mut handle) = signal();
        let counter = Arc::new(CountWaker::default());
        let waker = Waker::from(Arc::clone(&counter));
        assert!(handle.poll_unpin(&mut Context::from_waker(&waker)).is_pending());
        assert!(Arc::strong_count(&counter) > 2);
        drop(handle);
        assert_eq!(Arc::strong_count(&counter), 2);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_drop_signal_from_thread() {
        let (signal, shutdown) = signal();

        let _thread = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            drop(signal)
        });

        shutdown.await;
    }
}
