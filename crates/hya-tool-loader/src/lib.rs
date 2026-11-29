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
pub use v2::{
    LoadedNativeBundles, MinimalHostRuntime, NativeBundleLoader, load_v2, load_v2_from_path,
    noop_host_runtime,
};
pub use v2_tools::{load_installed_native_bundle, load_native_bundle};

use std::sync::Arc;

use hya_bundle::first_party_bundle;
use hya_tool::ToolRegistry;

/// Load the first-party native bundles `identities`, in order, into one
/// fresh [`ToolRegistry`] through [`load_native_bundle`], returning the
/// registry and each bundle's other [`NativeRegistrations`] keyed by bundle
/// id, in load order.
///
/// # Errors
///
/// Returns a diagnostic string when an identity is no first-party bundle or
/// [`load_native_bundle`] fails for it.
pub fn load_native_bundles(
    identities: &[&str],
    runtime: Arc<dyn HostRuntime>,
) -> Result<(ToolRegistry, Vec<(String, NativeRegistrations)>), String> {
    let registry = ToolRegistry::default();
    let mut loaded = Vec::with_capacity(identities.len());
    for &identity in identities {
        let catalog =
            first_party_bundle(identity).map_err(|error| format!("load {identity}: {error}"))?;
        let [bundle] = catalog.bundles() else {
            return Err(format!("load {identity}: expected one prepared bundle"));
        };
        let regs = load_native_bundle(&registry, bundle, Arc::clone(&runtime))?;
        loaded.push((identity.to_string(), regs));
    }
    Ok((registry, loaded))
}

/// Install every first-party native bundle that declares tools.
///
/// # Panics
///
/// Panics when [`builtin_bundles`] fails.
#[must_use]
pub fn builtins() -> ToolRegistry {
    builtin_bundles()
        .map(|(registry, _)| registry)
        .unwrap_or_else(|error| panic!("{error}"))
}

/// Load every first-party native bundle that declares tools through
/// [`load_native_bundles`].
///
/// # Errors
///
/// Returns a diagnostic string when a first-party bundle cannot be prepared
/// or loaded.
pub fn builtin_bundles() -> Result<(ToolRegistry, Vec<(String, NativeRegistrations)>), String> {
    let mut identities = Vec::new();
    for &identity in hya_bundle::FIRST_PARTY_BUNDLES {
        let catalog =
            first_party_bundle(identity).map_err(|error| format!("{identity}: {error}"))?;
        let native_with_tools = catalog.bundles().iter().any(|bundle| {
            bundle.runtime().is_some_and(|runtime| {
                runtime.kind == hya_bundle::PreparedRuntimeKind::Native
                    && runtime.abi_version == Some(2)
            }) && !bundle.tools().is_empty()
        });
        if native_with_tools {
            identities.push(identity);
        }
    }
    load_native_bundles(&identities, Arc::new(MinimalHostRuntime::empty()))
}

/// [`load_native_bundles`] with no host capabilities, returning only the
/// registry.
///
/// # Errors
///
/// As [`load_native_bundles`].
pub fn try_from_tool_families(identities: &[&str]) -> Result<ToolRegistry, String> {
    try_from_tool_families_with_runtime(identities, Arc::new(MinimalHostRuntime::empty()))
}

/// [`load_native_bundles`] returning only the registry.
///
/// # Errors
///
/// As [`load_native_bundles`].
pub fn try_from_tool_families_with_runtime(
    identities: &[&str],
    runtime: Arc<dyn HostRuntime>,
) -> Result<ToolRegistry, String> {
    load_native_bundles(identities, runtime).map(|(registry, _)| registry)
}

/// [`try_from_tool_families`] that panics on failure.
///
/// # Panics
///
/// Panics when [`load_native_bundles`] fails.
#[must_use]
pub fn from_tool_families(identities: &[&str]) -> ToolRegistry {
    try_from_tool_families(identities).unwrap_or_else(|error| panic!("{error}"))
}
