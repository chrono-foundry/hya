//! Catalog scopes: which catalog tier a turn binds.
//!
//! The [`crate::engine::RuntimeRegistry`] keeps one process-wide base snapshot. A
//! [`CatalogScope`] names the view a turn wants on top of it: the base alone
//! ([`CatalogScope::Global`] and [`CatalogScope::Directory`] without an
//! overlay) or the base plus one published [`ScopeOverlay`] (typically a
//! registered Project's bundles and plugins). Overlays are published and
//! dropped by [`ScopeKey`]; the registry composes each scope snapshot lazily
//! and rebuilds it when the base generation moves.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hya_native_v3_wire::domain::{ModelRef, ProjectId};

pub(crate) mod cache;

pub use cache::CatalogScopeCacheConfig;
pub(crate) use cache::ScopePin;

use crate::engine::agent_catalog::AgentCatalog;
use crate::engine::runtime_registry::RuntimeSource;

/// The catalog tier one turn or catalog read binds.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CatalogScope {
    /// No directory: the base snapshot (user skills only).
    Global,
    /// A directory outside any registered Project, with its own trust and inert tiers.
    Directory(PathBuf),
    /// A registered Project: the base snapshot plus the Project's overlay.
    Project {
        /// Project identity; the overlay key.
        id: ProjectId,
        /// The Project's workspace roots in order (first root wins).
        roots: Vec<PathBuf>,
    },
}

impl CatalogScope {
    /// The overlay key for this scope. Project roots are not part of the
    /// key: one Project has one overlay whatever its current root list.
    #[must_use]
    pub fn key(&self) -> ScopeKey {
        match self {
            Self::Global => ScopeKey::Global,
            Self::Directory(path) => ScopeKey::Directory(path.clone()),
            Self::Project { id, .. } => ScopeKey::Project(*id),
        }
    }

    /// The Project id, when this is a Project scope.
    #[must_use]
    pub fn project_id(&self) -> Option<ProjectId> {
        match self {
            Self::Project { id, .. } => Some(*id),
            Self::Global | Self::Directory(_) => None,
        }
    }

    /// The scope's roots: a Project's roots, a Directory's path, or none.
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        match self {
            Self::Global => &[],
            Self::Directory(path) => std::slice::from_ref(path),
            Self::Project { roots, .. } => roots,
        }
    }

    /// The registered Project roots. Directory and global scopes have none.
    #[must_use]
    pub(crate) fn project_roots(&self) -> &[PathBuf] {
        match self {
            Self::Project { roots, .. } => roots,
            Self::Global | Self::Directory(_) => &[],
        }
    }
}

/// Resolve a directory's identity, including aliases in the existing prefix
/// of a path whose final components do not exist yet.
///
/// # Errors
/// Returns path resolution errors.
pub(crate) fn canonical_project_path(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut missing = Vec::new();
    for prefix in absolute.ancestors() {
        match prefix.canonicalize() {
            Ok(mut resolved) => {
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = prefix.file_name() else {
                    return Err(error);
                };
                missing.push(name);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("an absolute path has a root")
}

/// Resolve the registered Project whose canonical root most specifically
/// contains the workdir. The store's recency order breaks ties.
///
/// # Errors
/// Returns database errors or a failure to resolve the working directory.
pub(crate) async fn resolve_project(
    store: &hya_store::SessionStore,
    workdir: &Path,
) -> Result<Option<hya_store::Project>, crate::core::CoreError> {
    let workdir = canonical_project_path(workdir).map_err(|error| {
        crate::core::CoreError::Invalid(format!("resolve {}: {error}", workdir.display()))
    })?;
    let mut best = None;
    let mut depth = 0;
    for row in store
        .list_projects()
        .await?
        .into_iter()
        .filter(|row| !row.project.archived)
    {
        let candidate = row
            .project
            .roots
            .iter()
            .filter_map(|root| canonical_project_path(Path::new(root)).ok())
            .filter(|root| workdir.starts_with(root))
            .map(|root| root.components().count())
            .max();
        if let Some(candidate) = candidate
            && candidate > depth
        {
            depth = candidate;
            best = Some(row.project);
        }
    }
    Ok(best)
}

/// Workdir-first order for inert catalog discovery. Keep each directory once,
/// then preserve the registered roots' order. Live Project sources use only
/// the registered roots.
#[must_use]
pub fn inert_catalog_dirs<'a>(workdir: Option<&'a Path>, roots: &'a [PathBuf]) -> Vec<&'a Path> {
    let mut seen = HashSet::new();
    workdir
        .into_iter()
        .chain(roots.iter().map(PathBuf::as_path))
        .filter(|directory| seen.insert(*directory))
        .collect()
}

/// Whether the workdir belongs to a trusted root, preferring the most specific root.
#[must_use]
pub(crate) fn trusted_workdir(
    workdir: &Path,
    roots: &[PathBuf],
    trusted_roots: &[PathBuf],
) -> bool {
    if trusted_roots.is_empty() {
        return false;
    }
    let Some(workdir) = workdir.canonicalize().ok() else {
        return false;
    };
    roots
        .iter()
        .filter_map(|root| Some((root, root.canonicalize().ok()?)))
        .filter(|(_, root)| workdir.starts_with(root))
        .max_by_key(|(_, root)| root.components().count())
        .is_some_and(|(root, _)| trusted_roots.contains(root))
}

/// Identity of one scope overlay in the registry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ScopeKey {
    /// The global scope.
    Global,
    /// One directory outside every registered Project.
    Directory(PathBuf),
    /// One registered Project.
    Project(ProjectId),
}

impl std::fmt::Display for ScopeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Global => f.write_str("global"),
            Self::Directory(path) => write!(f, "directory:{}", path.display()),
            Self::Project(id) => write!(f, "project:{id}"),
        }
    }
}

/// Everything one scope adds on top of the base snapshot.
///
/// The scope snapshot is the base snapshot with `catalog` replacing the
/// catalog, `bundle_sources` replacing the Bundle-kind sources except matching
/// installed stateful sources inherited from the base, and `plugin_sources` added (a scope Plugin source whose id the base already
/// publishes is skipped: configured plugins beat project manifests). The
/// same validation as a base publication applies.
#[derive(Clone)]
pub struct ScopeOverlay {
    /// The complete Agent/Bundle catalog of this scope (installed plus
    /// scope bundles).
    pub catalog: Arc<AgentCatalog>,
    /// The scope's Bundle-kind sources, including inherited stateless bundles.
    /// Matching installed stateful sources are inherited when a binding is made.
    pub bundle_sources: Vec<RuntimeSource>,
    /// Extra Plugin-kind sources (typically project plugins carrying hooks).
    /// Their hooks reach only bindings of this scope.
    pub plugin_sources: Vec<RuntimeSource>,
    /// Model leaves of the scope's bundles (`bundle id -> agent id ->
    /// model`), read from each scope bundle's own `config.yml`.
    pub bundle_models: BTreeMap<String, BTreeMap<String, ModelRef>>,
    /// Effort leaves read in the same transaction as the scope models.
    pub bundle_efforts: BTreeMap<String, BTreeMap<String, hya_provider::ReasoningEffort>>,
    /// Scope bundle id to the bundle's source directory. These ids shadow
    /// the user-scope model configuration of the same bundle id.
    pub project_bundle_dirs: BTreeMap<String, PathBuf>,
    /// Caller-defined digest of the inputs this overlay was built from;
    /// compare it with [`crate::engine::RuntimeRegistry::scope_overlay`] to skip a
    /// rebuild. The registry never interprets it.
    pub fingerprint: [u8; 32],
    /// Trusted roots for repository skill discovery. Absent preserves the host's default.
    pub trusted_skill_roots: Option<Vec<PathBuf>>,
    /// Isolated Project permission slot shared with existing turn bindings.
    pub permission: Option<hya_tool::PermissionPlane>,
}

impl ScopeOverlay {
    /// An overlay with `catalog` and nothing else.
    #[must_use]
    pub fn new(catalog: Arc<AgentCatalog>) -> Self {
        Self {
            catalog,
            bundle_sources: Vec::new(),
            plugin_sources: Vec::new(),
            bundle_models: BTreeMap::new(),
            bundle_efforts: BTreeMap::new(),
            project_bundle_dirs: BTreeMap::new(),
            fingerprint: [0; 32],
            trusted_skill_roots: None,
            permission: None,
        }
    }
}
