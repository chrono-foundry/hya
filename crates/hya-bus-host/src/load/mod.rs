//! Load bundles, plugins and MCP servers into runtime sources. The application
//! decides what to load and when, and answers what a bundle asks of hya.

#[cfg(all(unix, feature = "native-v3"))]
#[macro_use]
mod macros;
pub mod builtin;
pub mod bundle_runtime;
pub mod bus_bridge;
pub mod engine_stream;
pub mod files;
mod host;
#[cfg(all(unix, feature = "native-v3"))]
pub mod native_generation;
#[cfg(all(unix, feature = "native-v3"))]
pub mod native_rpc;
#[cfg(all(unix, feature = "native-v3"))]
pub mod native_v3;
/// Adapt plugin process handles to the engine runtime.
pub mod plugin_adapter;
/// Resolve plugin specs from config and per-root `.hya/plugins` manifests.
pub mod plugins;
pub mod process_bus;
pub mod project_mcp;
pub mod project_plugins;
pub mod runtime_reconcile;
pub mod runtime_source;

pub use host::HostServices;
#[cfg(all(unix, feature = "native-v3"))]
pub use host::StreamGovernor;

#[cfg(not(all(unix, feature = "native-v3")))]
pub mod native_v3 {
    pub fn unavailable(id: &str) -> String {
        let requirement = if cfg!(feature = "native-v3") {
            "a Unix host"
        } else {
            "the native-v3 feature"
        };
        format!("native bundle {id} requires {requirement}")
    }
}
