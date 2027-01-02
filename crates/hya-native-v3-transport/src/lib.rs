//! Shared ABI v3 transport for the native host and the standalone verification runner.

// conduit/negotiate/runtime are pure Rust/tokio with no unix-only APIs (and
// hya-native-v3-wire imposes no unix gating at this seam), so they are
// available on all platforms.
pub mod conduit;
pub mod negotiate;
pub mod payload;

pub use conduit::{Conduit, ConduitItem, Conduits};
pub use payload::{Attachment, Payload, Slab};

mod runtime;
pub use runtime::executor;
