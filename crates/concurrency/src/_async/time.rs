//! Async timers using Tokio natively or the blocking runtime's virtual clock in simulation.

#[cfg(all(feature = "fuzz", dst))]
use crate::sync::deterministic::Timer;
#[cfg(all(feature = "fuzz", dst))]
use std::{
    future::{poll_fn, Future, IntoFuture},
    pin::Pin,
    task::{ready, Context, Poll, Waker},
};

#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
use crate::sync::deterministic;

#[cfg(all(feature = "fuzz", dst))]
use std::time::Duration;
#[cfg(all(feature = "fuzz", dst))]
use tokio::time::MissedTickBehavior;

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::time::{
    error, interval, interval_at, sleep, sleep_until, timeout, timeout_at, Instant, Interval,
    Sleep, Timeout,
};

#[cfg(all(feature = "async-test", not(all(feature = "fuzz", dst))))]
pub use tokio::time::{advance, pause, resume};

#[cfg(all(feature = "fuzz", dst))]
pub use crate::sync::time::Instant;

/// Enables explicit paused-clock controls for the current simulation.
///
/// DST time is always virtual and automatically advances only when all workload tasks are
/// blocked, before and after this call. Unlike native Tokio, no wall clock is frozen here.
/// Panics outside the runtime or when paused controls are already enabled (including by
/// `start_paused = true`).
#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
pub fn pause() {
    deterministic::pause_time();
}

/// Jumps the virtual clock forward, notifies all due timers, then yields once.
///
/// The jump is immediate rather than a sleep: intermediate deadlines all observe the final
/// clock value. Awakened tasks need not finish before this returns. Panics outside the runtime,
/// if paused controls are not enabled, or on clock overflow. Idle-only automatic advancement
/// remains enabled, just as it does for Tokio's paused clock.
#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
pub async fn advance(duration: Duration) {
    deterministic::advance_time(duration);
    tokio::task::yield_now().await;
}

/// Disables the paused-clock controls for the current simulation.
///
/// DST time stays virtual. Panics outside the runtime or if paused controls are not enabled.
#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
pub fn resume() {
    deterministic::resume_time();
}

/// A cancellable timer owned by the current runtime execution.
///
/// Dropping the future removes its timer. Virtual time automatically advances only when all
/// workload tasks are blocked; paused-clock controls can also advance it explicitly. Timers
/// share the same clock as [`crate::sync::time`].
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
#[must_use = "timers do nothing unless polled"]
pub struct Sleep {
    deadline: Instant,
    timer: Option<Timer>,
    waker: Option<Waker>,
}

#[cfg(all(feature = "fuzz", dst))]
impl Sleep {
    /// Returns this timer's deadline.
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Returns whether the current virtual time has reached the deadline.
    pub fn is_elapsed(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Cancels the previous deadline and schedules a new one.
    ///
    /// A previously polled timer retains its last waker, so resetting it does not require
    /// another poll before the new deadline can wake its task.
    pub fn reset(self: Pin<&mut Self>, deadline: Instant) {
        let this = self.get_mut();
        this.timer = None;
        this.deadline = deadline;
        if let Some(waker) = &this.waker {
            this.timer = Some(Timer::new_async(deadline, waker.clone()));
        }
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        // Reset must retain the last poller even when this deadline is already elapsed.
        if this.waker.as_ref().is_none_or(|waker| !waker.will_wake(cx.waker())) {
            this.waker = Some(cx.waker().clone());
            if let Some(timer) = &this.timer {
                timer.set_waker(cx.waker().clone());
            }
        }
        if this.is_elapsed() {
            this.timer = None;
            return Poll::Ready(());
        }
        if this.timer.is_none() {
            this.timer = Some(Timer::new_async(this.deadline, cx.waker().clone()));
        }
        Poll::Pending
    }
}

/// Waits for the given duration on the current execution's virtual clock.
#[cfg(all(feature = "fuzz", dst))]
pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(Instant::now() + duration)
}

/// Waits until the given virtual deadline; past deadlines complete on the first poll.
#[cfg(all(feature = "fuzz", dst))]
pub const fn sleep_until(deadline: Instant) -> Sleep {
    Sleep { deadline, timer: None, waker: None }
}

/// A future that returns an error if its deadline expires before its inner future completes.
///
/// Dropping this value cancels both the future and its registered timer. The future is polled
/// before checking the timer, so an immediately ready result wins even at the deadline.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
#[must_use = "timeouts do nothing unless polled"]
pub struct Timeout<F> {
    future: Pin<Box<F>>,
    sleep: Sleep,
}

#[cfg(all(feature = "fuzz", dst))]
impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, error::Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Poll::Ready(value) = this.future.as_mut().poll(cx) {
            this.sleep.timer = None;
            return Poll::Ready(Ok(value));
        }
        Pin::new(&mut this.sleep).poll(cx).map(|()| Err(error::Elapsed(())))
    }
}

/// Limits the time available to a future, cancelling its timer when dropped.
#[cfg(all(feature = "fuzz", dst))]
pub fn timeout<F: IntoFuture>(duration: Duration, future: F) -> Timeout<F::IntoFuture> {
    timeout_at(Instant::now() + duration, future)
}

/// Limits a future to the given virtual deadline.
#[cfg(all(feature = "fuzz", dst))]
pub fn timeout_at<F: IntoFuture>(deadline: Instant, future: F) -> Timeout<F::IntoFuture> {
    Timeout { future: Box::pin(future.into_future()), sleep: sleep_until(deadline) }
}

/// A periodic timer whose first tick occurs at its configured start instant.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
pub struct Interval {
    sleep: Sleep,
    period: Duration,
    missed_tick_behavior: MissedTickBehavior,
}

#[cfg(all(feature = "fuzz", dst))]
impl Interval {
    /// Waits for the next scheduled tick. Cancelling this wait does not consume a tick.
    pub async fn tick(&mut self) -> Instant {
        poll_fn(|cx| self.poll_tick(cx)).await
    }

    /// Polls the next tick, retaining only the most recent caller's waker while pending.
    pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
        ready!(Pin::new(&mut self.sleep).poll(cx));
        let deadline = self.sleep.deadline();
        let now = Instant::now();
        // Tokio applies missed-tick behavior only after more than five milliseconds of drift.
        let next = if now.duration_since(deadline) > Duration::from_millis(5) {
            match self.missed_tick_behavior {
                MissedTickBehavior::Burst => deadline + self.period,
                MissedTickBehavior::Delay => now + self.period,
                MissedTickBehavior::Skip => {
                    let nanos = self.period.as_nanos() -
                        now.duration_since(deadline).as_nanos() % self.period.as_nanos();
                    // The positive remainder is at most period, hence fits Duration's fields.
                    now + Duration::new(
                        (nanos / 1_000_000_000) as u64,
                        (nanos % 1_000_000_000) as u32,
                    )
                }
            }
        } else {
            deadline + self.period
        };
        // Arm the next deadline only when the next tick is polled, as Tokio does.
        self.sleep = sleep_until(next);
        Poll::Ready(deadline)
    }

    /// Discards missed ticks and schedules one period after the current time.
    pub fn reset(&mut self) {
        self.reset_after(self.period);
    }

    /// Discards missed ticks and makes the next tick immediately ready.
    pub fn reset_immediately(&mut self) {
        self.reset_at(Instant::now());
    }

    /// Discards missed ticks and schedules the next tick after `after`.
    fn reset_after(&mut self, after: Duration) {
        self.reset_at(Instant::now() + after);
    }

    /// Sets the next deadline, discarding any previously missed ticks.
    pub fn reset_at(&mut self, deadline: Instant) {
        Pin::new(&mut self.sleep).reset(deadline);
    }

    /// Selects how the interval schedules the next deadline after missed ticks.
    pub const fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
        self.missed_tick_behavior = behavior;
    }

    /// Returns the interval between regular ticks.
    pub const fn period(&self) -> Duration {
        self.period
    }
}

/// Creates a periodic timer with an immediately ready first tick.
///
/// Panics if `period` is zero.
#[cfg(all(feature = "fuzz", dst))]
pub fn interval(period: Duration) -> Interval {
    interval_at(Instant::now(), period)
}

/// Creates a periodic timer starting at `start`, initially using [`MissedTickBehavior::Burst`].
///
/// Panics if `period` is zero.
#[cfg(all(feature = "fuzz", dst))]
pub fn interval_at(start: Instant, period: Duration) -> Interval {
    assert!(!period.is_zero(), "`period` must be non-zero.");
    Interval { sleep: sleep_until(start), period, missed_tick_behavior: MissedTickBehavior::Burst }
}

/// Errors returned by async time operations.
#[cfg(all(feature = "fuzz", dst))]
pub mod error {
    use std::{error::Error, fmt, io};

    /// The timeout deadline elapsed before its future completed.
    #[derive(Debug, Eq, PartialEq)]
    pub struct Elapsed(pub(super) ());

    impl fmt::Display for Elapsed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("deadline has elapsed")
        }
    }

    impl Error for Elapsed {}

    impl From<Elapsed> for io::Error {
        fn from(_: Elapsed) -> Self {
            io::ErrorKind::TimedOut.into()
        }
    }
}

#[cfg(all(test, feature = "async-test"))]
mod tests {
    use super::*;
    use crate::sync::Runtime;
    use std::time::Duration;

    #[test]
    fn a_resumed_clock_can_be_paused_again() {
        Runtime::new().run_async(|| async {
            for _ in 0..2 {
                // Panics if the clock is still paused.
                pause();
                let start = Instant::now();
                advance(Duration::from_secs(30)).await;
                assert_eq!(start.elapsed(), Duration::from_secs(30));
                resume();
            }
        });
    }
}
