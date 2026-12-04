//! Installs, removals, and the enabled set.

use std::path::{Path, PathBuf};

use crate::app::bundle_registry::{
    BundleInstallAction, BundleInstallOutcome, BundleInstallProvenance, BundleRegistry,
    BundleRegistryError, BundleUninstallOutcome, NamespaceInstallPolicy,
};
use crate::bundle_tooling::project_install::{
    find_project_bundle, install_project_bundle, remove_project_bundle,
};
use crate::server::BundleControlError;

use super::check::{install_candidate, reserved_agent_ids};
use super::{existing_registry, open_registry, project_error, store_error};
use crate::bundle_tooling::PublicPackageInspection;

/// Where an install writes.
pub(crate) enum InstallTarget<'a> {
    /// The user registry.
    User(&'a BundleRegistry),
    /// A `.hya/bundles` directory.
    Project(&'a Path),
}

/// What an install did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Installed {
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
pub(crate) async fn install(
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
pub(crate) async fn install_with_provenance(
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

/// What a removal deleted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Removed {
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
/// The id is absent or removal fails.
pub(crate) async fn remove(
    bundle_id: &str,
    project_dir: Option<&Path>,
) -> Result<Removed, BundleControlError> {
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
pub(crate) fn project_bundle(
    dir: &Path,
    bundle_id: &str,
) -> Result<crate::bundle_tooling::project_install::ProjectBundle, BundleControlError> {
    find_project_bundle(dir, bundle_id).map_err(project_error)
}

/// Enable or disable a bundle id in every scope.
///
/// # Errors
/// The registry write fails.
pub(crate) async fn set_enabled(bundle_id: &str, enabled: bool) -> Result<(), BundleControlError> {
    open_registry()
        .await?
        .set_bundle_enabled(bundle_id, enabled)
        .await
        .map_err(store_error)?;
    Ok(())
}
