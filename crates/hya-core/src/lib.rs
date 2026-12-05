//! Minimal execution kernel: the three-primitive turn loop over the session
//! event log (ADR-0033), the internal native bundle loader, and the shared
//! [`CoreError`].
//!
//! The full-mode session engine runs on this kernel from `crate::engine`.

/// Shared error type for the kernel and the engine built on it.
pub(crate) mod error;
/// Minimal execution kernel.
pub mod kernel;

pub(crate) mod line_window;
pub(crate) mod output_cap;
pub(crate) mod scan_pool;

pub use error::CoreError;
