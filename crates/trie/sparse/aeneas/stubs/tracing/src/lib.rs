//! A no-op stand-in for `tracing`: events expand to nothing, spans are inert values and
//! `#[instrument]` leaves the function unchanged. Used only to extract the Lean model.
#![no_std]
#![allow(missing_docs, missing_debug_implementations)]

pub use tracing_attributes::instrument;

/// An inert span.
#[derive(Debug, Clone, Default)]
pub struct Span;

/// An inert entered span.
#[derive(Debug)]
pub struct EnteredSpan;

/// An inert span guard.
#[derive(Debug)]
pub struct Entered<'a>(core::marker::PhantomData<&'a ()>);

impl Span {
    pub const fn current() -> Self {
        Self
    }
    pub const fn none() -> Self {
        Self
    }
    pub const fn enter(&self) -> Entered<'_> {
        Entered(core::marker::PhantomData)
    }
    pub const fn entered(self) -> EnteredSpan {
        EnteredSpan
    }
    pub fn in_scope<T>(&self, f: impl FnOnce() -> T) -> T {
        f()
    }
}

impl EnteredSpan {
    pub const fn exit(self) -> Span {
        Span
    }
}

pub mod field {
    #[derive(Debug, Clone, Copy)]
    pub struct Empty;
}

#[macro_export]
macro_rules! event { ($($t:tt)*) => {}; }
#[macro_export]
macro_rules! trace { ($($t:tt)*) => {}; }
#[macro_export]
macro_rules! debug { ($($t:tt)*) => {}; }
#[macro_export]
macro_rules! info { ($($t:tt)*) => {}; }
#[macro_export]
macro_rules! warn { ($($t:tt)*) => {}; }
#[macro_export]
macro_rules! error { ($($t:tt)*) => {}; }
#[macro_export]
macro_rules! span { ($($t:tt)*) => { $crate::Span }; }
#[macro_export]
macro_rules! trace_span { ($($t:tt)*) => { $crate::Span }; }
#[macro_export]
macro_rules! debug_span { ($($t:tt)*) => { $crate::Span }; }
#[macro_export]
macro_rules! info_span { ($($t:tt)*) => { $crate::Span }; }
#[macro_export]
macro_rules! warn_span { ($($t:tt)*) => { $crate::Span }; }
#[macro_export]
macro_rules! error_span { ($($t:tt)*) => { $crate::Span }; }
#[macro_export]
macro_rules! enabled { ($($t:tt)*) => { false }; }
