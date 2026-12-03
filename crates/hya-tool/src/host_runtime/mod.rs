//! Host-side capabilities and extension adapters used by the runtime and native RPC dispatcher.

mod error;
mod extensions;
mod host;
mod scoped;

pub use error::HostError;
pub use extensions::*;
pub use host::*;
pub use hya_proto::SESSION_FENCE_CLAIMS;
pub use scoped::ScopedHostRuntime;
