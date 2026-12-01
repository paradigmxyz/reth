//! Scoped access to scheduler-managed execution-local values.

use shuttle::lazy_static::Lazy;

/// Lazily initialized storage shared by tasks in one simulation execution.
///
/// The value is initialized on first access and dropped at the end of that execution.
/// Each later execution initializes a fresh value. Access requires an active runtime.
#[derive(Debug)]
pub struct ExecutionLocal<T: Sync> {
    value: Lazy<T>,
}

impl<T: Sync> ExecutionLocal<T> {
    /// Creates execution-local storage initialized by `initialize` on first access in each run.
    pub const fn new(initialize: fn() -> T) -> Self {
        Self { value: Lazy::new(initialize) }
    }

    /// Calls `f` with this execution's value, initializing it first if necessary.
    ///
    /// The result cannot borrow the value, so references cannot outlive the execution.
    /// Panics when called outside an active simulation runtime.
    pub fn with<R>(&'static self, f: impl for<'a> FnOnce(&'a T) -> R) -> R {
        f(self.value.get())
    }
}
