//! Host-side loading of Lockstep Native ABI v2 bundles. Every native bundle
//! loads and registers its tools through
//! [`load_native_bundle`], driven only by its own `resources.tools`
//! descriptors.

mod library;
mod v2;
mod v2_tools;

pub use hya_runtime_abi::{
    AbiError, HostRuntime, NativeAbiV2, NativePluginContext, NativeRegistrations,
};
pub use library::PREBUILT_BUNDLES_DIR_ENV;
pub use v2::{MinimalHostRuntime, load_v2, load_v2_from_path, noop_host_runtime};
pub use v2_tools::{LoadError, load_installed_native_bundle, load_native_bundle};
