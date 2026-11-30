//! Installs, removals, and the enabled set.

use std::path::{Path, PathBuf};

use crate::project_install::{find_project_bundle, install_project_bundle, remove_project_bundle};
use hya_app::bundle_registry::{
    BundleInstallAction, BundleInstallOutcome, BundleInstallProvenance, BundleRegistry,
    BundleRegistryError, BundleUninstallOutcome, NamespaceInstallPolicy,
};
use hya_server::{BUNDLE_IMMUTABLE, BundleControlError};

use super::check::{install_candidate, reserved_agent_ids};
use super::{existing_registry, failure, open_registry, project_error, store_error};
use crate::PublicPackageInspection;

/// Where an install writes.
pub enum InstallTarget<'a> {
    /// The user registry.
    User(&'a BundleRegistry),
    /// A `.hya/bundles` directory.
    Project(&'a Path),
}

/// What an install did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Installed {
    /// What changed.
    pub action: BundleInstallAction,
    /// The registry generation (user installs).
    pub generation: Option<u64>,
    /// The project bundle directory (project installs).
    pub path: Option<PathBuf>,
}

/// Install an inspected, self-checked package.
///
/// # Errors
/// The install conflicts or the registry/project write fails.
pub async fn install(
    public: PublicPackageInspection,
    policy: NamespaceInstallPolicy,
    target: InstallTarget<'_>,
) -> Result<Installed, BundleControlError> {
    install_with_provenance(public, policy, target, None).await
}

/// Install an inspected, self-checked package with optional user-scope provenance.
///
/// # Errors
/// The install conflicts, the proof is not valid for this target or package,
/// or the registry/project write fails.
pub async fn install_with_provenance(
    public: PublicPackageInspection,
    policy: NamespaceInstallPolicy,
    target: InstallTarget<'_>,
    provenance: Option<BundleInstallProvenance>,
) -> Result<Installed, BundleControlError> {
    match target {
        InstallTarget::User(registry) => {
            let outcome = registry
                .install_with_provenance(
                    &reserved_agent_ids(),
                    policy,
                    install_candidate(&public),
                    provenance,
                )
                .await
                .map_err(store_error)?;
            let (action, generation) = match outcome {
                BundleInstallOutcome::Installed { generation } => {
                    (BundleInstallAction::Install, generation)
                }
                BundleInstallOutcome::Replaced { generation } => (
                    BundleInstallAction::Replace {
                        installed_version: String::new(),
                    },
                    generation,
                ),
                BundleInstallOutcome::Unchanged { generation } => {
                    (BundleInstallAction::Unchanged, generation)
                }
            };
            Ok(Installed {
                action,
                generation: Some(generation),
                path: None,
            })
        }
        InstallTarget::Project(dir) => {
            if provenance.is_some() {
                return Err(super::invalid(
                    "Sigstore provenance requires a user-scope install",
                ));
            }
            let plan = install_project_bundle(dir, public.files, &reserved_agent_ids(), policy)
                .map_err(project_error)?;
            Ok(Installed {
                action: plan.action,
                generation: None,
                path: Some(plan.target),
            })
        }
    }
}

/// Refuse trusted presets and first-party bundles: they cannot be removed or disabled.
fn ensure_mutable(bundle_id: &str, verb: &str) -> Result<(), BundleControlError> {
    let presets = hya_app::trusted_preset_inventory().map_err(failure)?;
    if presets.iter().any(|preset| preset.id == bundle_id) {
        return Err(BundleControlError::new(
            BUNDLE_IMMUTABLE,
            format!("immutable trusted preset `{bundle_id}` cannot be {verb}"),
        ));
    }
    Ok(())
}

/// What a removal deleted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Removed {
    /// A registry row; the new registry generation.
    User {
        /// Registry generation after the removal.
        generation: u64,
    },
    /// A project bundle directory.
    Project {
        /// The deleted directory.
        path: PathBuf,
    },
}

/// Remove an installed bundle from the user registry, or from `project_dir`.
///
/// # Errors
/// The id is a preset or first-party bundle, is not installed there, or the removal fails.
pub async fn remove(
    bundle_id: &str,
    project_dir: Option<&Path>,
) -> Result<Removed, BundleControlError> {
    ensure_mutable(bundle_id, "removed")?;
    if let Some(dir) = project_dir {
        let removed = remove_project_bundle(dir, bundle_id).map_err(project_error)?;
        return Ok(Removed::Project {
            path: removed.dir().to_path_buf(),
        });
    }
    let installed = match existing_registry().await? {
        Some(registry) => {
            let snapshot = registry.snapshot().await.map_err(store_error)?;
            let found = snapshot
                .bundles
                .iter()
                .any(|record| record.bundle_id == bundle_id)
                || snapshot
                    .unreadable
                    .iter()
                    .any(|record| record.bundle_id == bundle_id);
            found.then_some(registry)
        }
        None => None,
    };
    let Some(registry) = installed else {
        let first_party = hya_app::first_party_catalogs()
            .map_err(failure)?
            .iter()
            .any(|catalog| {
                catalog
                    .bundles()
                    .iter()
                    .any(|bundle| bundle.identity().id == bundle_id)
            });
        if first_party {
            return Err(BundleControlError::new(
                BUNDLE_IMMUTABLE,
                format!("immutable first-party bundle `{bundle_id}` cannot be removed"),
            ));
        }
        return Err(store_error(BundleRegistryError::BundleNotFound {
            bundle_id: bundle_id.to_string(),
        }));
    };
    let BundleUninstallOutcome::Removed { generation } =
        registry.uninstall(bundle_id).await.map_err(store_error)?;
    Ok(Removed::User { generation })
}

/// Look up a project bundle for a confirmation prompt.
///
/// # Errors
/// It is not installed in `dir`.
pub fn project_bundle(
    dir: &Path,
    bundle_id: &str,
) -> Result<crate::project_install::ProjectBundle, BundleControlError> {
    find_project_bundle(dir, bundle_id).map_err(project_error)
}

/// Enable or disable a bundle id in every scope.
///
/// # Errors
/// The id is a trusted preset (always on) or the registry write fails.
pub async fn set_enabled(bundle_id: &str, enabled: bool) -> Result<(), BundleControlError> {
    ensure_mutable(bundle_id, "disabled")?;
    open_registry()
        .await?
        .set_bundle_enabled(bundle_id, enabled)
        .await
        .map_err(store_error)?;
    Ok(())
}
