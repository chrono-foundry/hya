//! Optional runtime hooks for preparing bundle source trees.
//!
//! Without these hooks `hya-bundle` only decodes and verifies pre-prepared
//! bundle catalogs. Offline/dev-mode tooling (`crate::prepare`, installed by
//! `hya_backend::bundle_tooling`) registers these hooks at process startup when source-directory preparation
//! (in-tree Cargo builds or project `.hya/bundles` hot-reload) is enabled.

use std::path::Path;
use std::sync::OnceLock;

use crate::{BundleError, BundleSource, PreparedCatalog};

/// Function signature for preparing a raw [`BundleSource`] into a [`PreparedCatalog`].
pub type SourcePreparerFn = fn(BundleSource) -> Result<PreparedCatalog, BundleError>;

/// Function signature for reading `(bundle_id, namespace)` from a raw bundle source directory.
pub type IdentityReaderFn = fn(&Path) -> Result<(String, String), BundleError>;

struct SourceHooks {
    prepare: SourcePreparerFn,
    read_identity: IdentityReaderFn,
}

static SOURCE_HOOKS: OnceLock<SourceHooks> = OnceLock::new();

/// Register the bundle source-preparation callbacks for this process.
///
/// Subsequent calls are no-ops once registered.
pub fn register_source_preparer(prepare: SourcePreparerFn, read_identity: IdentityReaderFn) {
    let _ = SOURCE_HOOKS.set(SourceHooks {
        prepare,
        read_identity,
    });
}

/// Whether a source-preparation hook is currently registered.
#[must_use]
pub fn has_source_preparer() -> bool {
    SOURCE_HOOKS.get().is_some()
}

/// Prepare a raw [`BundleSource`] through the registered tooling hook.
///
/// # Errors
///
/// Returns [`BundleError::InvalidManifest`] if no source preparer has been
/// registered, or propagates any preparation error from the hook.
pub fn prepare_source_via_hook(source: BundleSource) -> Result<PreparedCatalog, BundleError> {
    let hooks = SOURCE_HOOKS
        .get()
        .ok_or_else(|| BundleError::InvalidManifest {
            source_name: source.name().to_string(),
            detail: "bundle source preparation requires tooling hook registration \
                 (install pre-prepared `.hyabundle` packages or register `hya-bundle-prepare`)"
                .to_string(),
        })?;
    (hooks.prepare)(source)
}

/// Read `(bundle_id, namespace)` from a source directory through the registered tooling hook.
///
/// # Errors
///
/// Returns [`BundleError::InvalidManifest`] if no source preparer has been
/// registered, or propagates any identity-read error from the hook.
pub fn read_bundle_identity_via_hook(root: &Path) -> Result<(String, String), BundleError> {
    let hooks = SOURCE_HOOKS
        .get()
        .ok_or_else(|| BundleError::InvalidManifest {
            source_name: root.display().to_string(),
            detail: "bundle manifest identity reading requires tooling hook registration"
                .to_string(),
        })?;
    (hooks.read_identity)(root)
}
