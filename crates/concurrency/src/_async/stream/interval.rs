//! Interval streams using the selected runtime's virtual clock.

use crate::_async::time::{Instant, Interval};
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio_stream::Stream;

/// A stream of scheduled ticks from the selected interval implementation.
///
/// The stream never terminates and retains the interval's missed-tick behavior.
#[derive(Debug)]
pub struct IntervalStream {
    inner: Interval,
}

impl IntervalStream {
    /// Wraps an interval without changing its next tick or missed-tick behavior.
    pub const fn new(interval: Interval) -> Self {
        Self { inner: interval }
    }

    /// Returns the interval, preserving its next scheduled tick.
    pub fn into_inner(self) -> Interval {
        self.inner
    }
}

impl Stream for IntervalStream {
    type Item = Instant;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_tick(cx).map(Some)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (usize::MAX, None)
    }
}

impl AsRef<Interval> for IntervalStream {
    fn as_ref(&self) -> &Interval {
        &self.inner
    }
}

impl AsMut<Interval> for IntervalStream {
    fn as_mut(&mut self) -> &mut Interval {
        &mut self.inner
    }
}
