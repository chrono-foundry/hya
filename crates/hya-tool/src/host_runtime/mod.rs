//! Host-side capabilities and extension adapters used by the runtime and native RPC dispatcher.

mod error;
mod extensions;
mod host;
mod scoped;

pub use error::HostError;
pub use extensions::*;
pub use host::*;
pub use hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS;
pub use scoped::ScopedHostRuntime;
