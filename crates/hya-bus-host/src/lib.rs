//! The hya-bus of the host: bundle manifests and selection, and with the
//! `runtime` feature the live table of mounted tools, agents and hooks.
#![recursion_limit = "256"]

pub mod bundle;
#[cfg(feature = "runtime")]
pub mod load;
#[cfg(feature = "runtime")]
mod runtime;

#[cfg(feature = "runtime")]
use hya_model::provider;
#[cfg(all(unix, feature = "native-v3"))]
pub use hya_native_v3_host::tool_loader;
#[cfg(feature = "runtime")]
pub use hya_plugin_host::plugin;
#[cfg(feature = "runtime")]
use hya_session::store;
#[cfg(feature = "runtime")]
use hya_tool_runtime::tool;
use hya_version as version;
#[cfg(feature = "runtime")]
pub use runtime::*;

#[cfg(all(test, feature = "runtime"))]
#[path = "../../../tests/fixtures/permission_gate.rs"]
mod permission_gate;
