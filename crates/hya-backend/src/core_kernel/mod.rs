//! Minimal execution kernel: the three-primitive turn loop over the session
//! event log (ADR-0033), the internal native bundle loader, and the shared
//! [`CoreError`].
//!
//! The full-mode session engine (`hya-engine`) runs on this kernel.

/// Shared error type for the kernel and the engine built on it.
pub(crate) mod error;
/// Minimal execution kernel.
pub mod kernel;

pub(crate) mod line_window;
pub mod output_cap;
pub(crate) mod scan_pool;
#[cfg(test)]
mod test_alloc;

pub use error::CoreError;
