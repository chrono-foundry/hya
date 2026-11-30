//! Bundle management shared by `hya bundle` and the server's bundle routes
//! (`ListBundles`, `InstallBundle`, `UninstallBundle`, `SetBundleEnabled`):
//! the user registry, `.hya/bundles` project directories, package
//! validation and self-check, and the disabled set. [`BundleManager`] is the
//! server's [`hya_server::BundleControl`]; the `hya` entry plugs it in.

use std::fs;
use std::path::Path;

use hya_app::bundle_registry::{BundleRegistry, BundleRegistryError};
use hya_app::project_bundles::ProjectBundleError;
use hya_server::{
    BUNDLE_CONFLICT, BUNDLE_CONTROL_FAILURE, BUNDLE_INVALID_REQUEST, BUNDLE_NOT_FOUND,
    BundleControlError,
};

mod changes;
mod check;
mod listings;

pub use changes::{
    InstallTarget, Installed, Removed, install, install_with_provenance, project_bundle, remove,
    set_enabled,
};
pub use check::{
    SelfCheck, inspect_installable, inspect_package, install_candidate, reserved_agent_ids,
    run_check, run_self_check, validate_package_path, verify_install_provenance,
};
pub use listings::{BundleManager, listings, listings_for};

/// `ListBundles` scope labels.
pub const SCOPE_USER: &str = "user";
/// Project bundles (`<directory>/.hya/bundles`).
pub const SCOPE_PROJECT: &str = "project";
/// Trusted presets and first-party bundles shipped with hya.
pub const SCOPE_FIRST_PARTY: &str = "first_party";

fn invalid(message: impl Into<String>) -> BundleControlError {
    BundleControlError::new(BUNDLE_INVALID_REQUEST, message)
}

fn failure(message: impl std::fmt::Display) -> BundleControlError {
    BundleControlError::new(BUNDLE_CONTROL_FAILURE, message.to_string())
}

/// A registry or project failure, with the policy failures `overwrite` resolves explained.
#[must_use]
pub fn store_error(error: BundleRegistryError) -> BundleControlError {
    match error {
        BundleRegistryError::NamespaceConflict {
            namespace,
            existing_bundle_id,
            incoming_bundle_id,
        } => BundleControlError::new(
            BUNDLE_CONFLICT,
            format!(
                "NAMESPACE_CONFLICT: namespace {namespace} is owned by {existing_bundle_id}; \
                 install with overwrite (`--overwrite`) to replace it with {incoming_bundle_id}"
            ),
        ),
        BundleRegistryError::BundleDowngradeRequired {
            bundle_id,
            installed_version,
            incoming_version,
        } => BundleControlError::new(
            BUNDLE_CONFLICT,
            format!(
                "BUNDLE_DOWNGRADE_REQUIRED: {bundle_id} is installed at {installed_version}; \
                 install with overwrite (`--overwrite`) to install {incoming_version}"
            ),
        ),
        BundleRegistryError::BundleContentConflict { bundle_id, version } => {
            BundleControlError::new(
                BUNDLE_CONFLICT,
                format!(
                    "BUNDLE_CONTENT_CONFLICT: project bundle {bundle_id} {version} has different \
                 content; bump the version or install with overwrite (`--overwrite`)"
                ),
            )
        }
        error @ BundleRegistryError::BundleNotFound { .. } => {
            BundleControlError::new(BUNDLE_NOT_FOUND, error.to_string())
        }
        error @ BundleRegistryError::BundleAgentIdReserved { .. } => invalid(error.to_string()),
        error => failure(error),
    }
}

/// A project bundle failure (see [`store_error`]).
#[must_use]
pub fn project_error(error: ProjectBundleError) -> BundleControlError {
    match error {
        ProjectBundleError::Registry(error) => store_error(error),
        ProjectBundleError::Bundle(error) => invalid(error.to_string()),
        error @ ProjectBundleError::DirectoryOccupied { .. } => {
            BundleControlError::new(BUNDLE_CONFLICT, error.to_string())
        }
        error => failure(error),
    }
}

/// Open the user registry, creating it when missing.
///
/// # Errors
/// The registry directory cannot be created or the database opened.
pub async fn open_registry() -> Result<BundleRegistry, BundleControlError> {
    let path = hya_app::bundle_registry_path();
    let parent = path
        .parent()
        .ok_or_else(|| failure("bundle registry path has no parent"))?;
    fs::create_dir_all(parent).map_err(|error| {
        failure(format!(
            "create bundle registry directory {}: {error}",
            parent.display()
        ))
    })?;
    connect(&path).await
}

/// Open the user registry only when it already exists, so reads never create it.
///
/// # Errors
/// The registry exists but cannot be opened.
pub async fn existing_registry() -> Result<Option<BundleRegistry>, BundleControlError> {
    let path = hya_app::bundle_registry_path();
    let exists = path.try_exists().map_err(|error| {
        failure(format!(
            "inspect bundle registry path {}: {error}",
            path.display()
        ))
    })?;
    if !exists {
        return Ok(None);
    }
    connect(&path).await.map(Some)
}

async fn connect(path: &Path) -> Result<BundleRegistry, BundleControlError> {
    let path = path
        .to_str()
        .ok_or_else(|| failure("bundle registry path is not valid UTF-8"))?;
    BundleRegistry::connect(path)
        .await
        .map_err(|error| failure(format!("open bundle registry: {error}")))
}
