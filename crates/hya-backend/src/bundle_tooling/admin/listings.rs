//! The administrative bundle inventory and the server's bundle manager.

use std::collections::BTreeSet;
use std::path::Path;

use crate::app::bundle_registry::NamespaceInstallPolicy;
use crate::bundle_tooling::project_install::project_bundles;
use crate::server::{BundleControlError, BundleListing, BundleListingComponents};
use hya_bundle::{Bundle, PreparedCatalog};

use super::changes::{InstallTarget, install, remove, set_enabled};
use super::check::{inspect_installable, run_self_check};
use super::{SCOPE_PROJECT, SCOPE_USER, existing_registry, failure, open_registry, store_error};

/// What one prepared bundle contributes.
fn components(prepared: &PreparedCatalog, bundle: &Bundle) -> BundleListingComponents {
    let id = &bundle.identity().id;
    let ids = |resources: &[hya_bundle::PreparedResource]| {
        resources
            .iter()
            .map(|resource| resource.stable_id.clone())
            .collect::<Vec<_>>()
    };
    BundleListingComponents {
        agents: bundle
            .agents()
            .iter()
            .map(|agent| agent.id.as_str().to_string())
            .collect(),
        skills: ids(bundle.skills()),
        tools: ids(bundle.tools()),
        mcp_servers: ids(bundle.mcp()),
        permission_modes: prepared
            .bundle_permission_modes(id)
            .iter()
            .map(|mode| format!("{id}/{}", mode.id))
            .collect(),
        apis: prepared
            .bundle_apis(id)
            .iter()
            .map(|api| format!("{} {}", api.method, api.path))
            .collect(),
        hooks: u32::try_from(bundle.hooks().len()).unwrap_or(u32::MAX),
        tui: bundle.tui().is_some(),
        tui_permissions: bundle
            .tui()
            .map(|tui| tui.permissions.clone())
            .unwrap_or_default(),
    }
}

fn listing(
    prepared: &PreparedCatalog,
    bundle: &Bundle,
    scope: &str,
    state: &str,
    enabled: bool,
) -> BundleListing {
    let identity = bundle.identity();
    BundleListing {
        id: identity.id.clone(),
        version: identity.version.clone(),
        publisher: identity.publisher.clone(),
        scope: scope.to_string(),
        kind: bundle.kind().as_str().to_string(),
        state: state.to_string(),
        enabled,
        removable: true,
        description: String::new(),
        prepared_digest: bundle.digest().to_string(),
        error: String::new(),
        components: components(prepared, bundle),
    }
}

/// The administrative inventory of the user registry and one optional `project_dir` (`.hya/bundles`).
/// States and shadowing are computed from these rows. The published catalog
/// can include other Project roots or retained generations. Sorted by id then scope.
///
/// # Errors
/// The registry cannot be read.
pub(crate) async fn listings(
    project_dir: Option<&Path>,
) -> Result<Vec<BundleListing>, BundleControlError> {
    let selection = crate::app::builtin_selection_for(false, None).map_err(failure)?;
    listings_for(project_dir, &selection).await
}

/// [`listings`] evaluated against an explicit built-in bundle selection (for
/// example `--bare`).
///
/// # Errors
/// The registry cannot be read.
pub(crate) async fn listings_for(
    project_dir: Option<&Path>,
    selection: &hya_bundle::BuiltinBundleSelection,
) -> Result<Vec<BundleListing>, BundleControlError> {
    hya_bundle::prepare::install_source_preparer();
    let registry = existing_registry().await?;
    let (disabled, installed, unreadable) = match &registry {
        Some(registry) => {
            let snapshot = registry
                .snapshot_with_catalogs()
                .await
                .map_err(store_error)?;
            (
                registry.disabled_bundle_ids().await.map_err(store_error)?,
                snapshot.bundles,
                snapshot.unreadable,
            )
        }
        None => (BTreeSet::new(), Vec::new(), Vec::new()),
    };
    let project = project_dir.map(project_bundles).unwrap_or_default();
    let mut higher_ids = BTreeSet::new();
    let mut higher_namespaces = BTreeSet::new();
    let mut rows = Vec::new();
    for entry in &project {
        let bundle = match entry {
            Ok(bundle) => bundle,
            Err(unreadable) => {
                let id = hya_bundle::prepare::read_bundle_identity(&unreadable.dir)
                    .map(|(id, _)| id)
                    .unwrap_or_else(|_| unreadable.dir.display().to_string());
                rows.push(BundleListing {
                    enabled: !disabled.contains(&id),
                    id,
                    scope: SCOPE_PROJECT.to_string(),
                    state: "unreadable".to_string(),
                    error: unreadable.error.to_string(),
                    ..BundleListing::default()
                });
                continue;
            }
        };
        let id = bundle.bundle_id().to_string();
        let enabled = !selection.is_bare() && !disabled.contains(&id);
        if enabled {
            higher_ids.insert(id);
            higher_namespaces.insert(bundle.bundle().namespace().to_string());
        }
        rows.push(listing(
            bundle.prepared(),
            bundle.bundle(),
            SCOPE_PROJECT,
            if enabled { "active" } else { "disabled" },
            enabled,
        ));
    }
    for record in unreadable {
        rows.push(BundleListing {
            id: record.bundle_id.clone(),
            version: record.version.clone(),
            publisher: record.publisher.clone(),
            scope: SCOPE_USER.to_string(),
            state: "unreadable".to_string(),
            enabled: !disabled.contains(&record.bundle_id),
            removable: true,
            error: record.error,
            ..BundleListing::default()
        });
    }
    for loaded in &installed {
        let record = &loaded.record;
        let bundle = &loaded.prepared.bundles()[0];
        let enabled =
            selection.is_enabled(&record.bundle_id) && !disabled.contains(&record.bundle_id);
        let shadowed = higher_ids.contains(&record.bundle_id)
            || higher_namespaces.contains(bundle.namespace());
        let state = match (enabled, shadowed) {
            (false, _) => "disabled",
            (true, true) => "shadowed",
            (true, false) => "active",
        };
        rows.push(listing(
            &loaded.prepared,
            bundle,
            SCOPE_USER,
            state,
            enabled,
        ));
    }
    let rank = |scope: &str| match scope {
        SCOPE_PROJECT => 0,
        SCOPE_USER => 1,
        _ => 2,
    };
    rows.sort_by(|left, right| {
        (left.id.as_str(), rank(&left.scope)).cmp(&(right.id.as_str(), rank(&right.scope)))
    });
    Ok(rows)
}

/// The server's bundle management: the same operations `hya bundle` runs.
#[derive(Clone, Debug, Default)]
pub(crate) struct BundleManager {
    builtin_selection: Option<hya_bundle::BuiltinBundleSelection>,
}

impl BundleManager {
    /// Construct a manager pinned to an explicit built-in bundle selection
    /// (such as `--bare` on `hya server run --bare`).
    #[must_use]
    pub(crate) fn with_selection(selection: hya_bundle::BuiltinBundleSelection) -> Self {
        Self {
            builtin_selection: Some(selection),
        }
    }
}

impl BundleManager {
    /// The installed and single-directory project bundle inventory, sorted
    /// by id then scope. `project_dir` is the request directory's
    /// `.hya/bundles`, `None` without one.
    pub(crate) async fn list(
        &self,
        project_dir: Option<&Path>,
    ) -> Result<Vec<BundleListing>, BundleControlError> {
        match &self.builtin_selection {
            Some(selection) => listings_for(project_dir, selection).await,
            None => listings(project_dir).await,
        }
    }

    /// Install the `.hyabundle` package at `package` into the user registry,
    /// or into `project_dir` when given. Returns the bundle id.
    pub(crate) async fn install(
        &self,
        package: &Path,
        project_dir: Option<&Path>,
        overwrite: bool,
    ) -> Result<String, BundleControlError> {
        let public = inspect_installable(package)?;
        run_self_check(&public).await?;
        let bundle_id = public
            .prepared
            .bundles()
            .first()
            .map(|bundle| bundle.identity().id.clone())
            .unwrap_or_default();
        let policy = if overwrite {
            NamespaceInstallPolicy::OverwriteConflicts
        } else {
            NamespaceInstallPolicy::DenyConflicts
        };
        match project_dir {
            Some(dir) => install(public, policy, InstallTarget::Project(dir)).await?,
            None => {
                let registry = open_registry().await?;
                install(public, policy, InstallTarget::User(&registry)).await?
            }
        };
        Ok(bundle_id)
    }

    /// Remove an installed bundle from the user registry, or from `project_dir` when given.
    pub(crate) async fn uninstall(
        &self,
        bundle_id: &str,
        project_dir: Option<&Path>,
    ) -> Result<(), BundleControlError> {
        remove(bundle_id, project_dir).await?;
        Ok(())
    }

    /// Enable or disable a bundle id in every scope.
    pub(crate) async fn set_enabled(
        &self,
        bundle_id: &str,
        enabled: bool,
    ) -> Result<(), BundleControlError> {
        set_enabled(bundle_id, enabled).await
    }
}
