//! Host-side loading of Lockstep Native ABI v2 bundles. Every native bundle,
//! first-party or installed, loads and registers its tools through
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

use std::sync::Arc;

use hya_bundle::first_party_bundle;
use hya_tool::ToolRegistry;

/// Load the first-party native bundles `identities`, in order, into
/// `registry` through [`load_native_bundle`], returning each bundle's other
/// [`NativeRegistrations`] keyed by bundle id, in load order.
///
/// # Errors
///
/// An identity is no first-party bundle, or [`load_native_bundle`] fails for it.
pub fn load_native_bundles(
    registry: &ToolRegistry,
    identities: &[&str],
    runtime: Arc<dyn HostRuntime>,
) -> Result<Vec<(String, NativeRegistrations)>, LoadError> {
    let mut loaded = Vec::with_capacity(identities.len());
    for &identity in identities {
        let catalog = first_party_bundle(identity)
            .map_err(|error| LoadError::Bundle(format!("load {identity}: {error}")))?;
        let [bundle] = catalog.bundles() else {
            return Err(LoadError::Bundle(format!(
                "load {identity}: expected one prepared bundle"
            )));
        };
        let regs = load_native_bundle(registry, bundle, Arc::clone(&runtime))?;
        loaded.push((identity.to_string(), regs));
    }
    Ok(loaded)
}
