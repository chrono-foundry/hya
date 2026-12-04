//! Project bundle sources: `.hya/bundles/<name>/` source directories.
//!
//! Project bundles are the highest-precedence catalog tier of a registered
//! Project: they load from `<root>/.hya/bundles` of every Project root in
//! order (first root wins on id or namespace), a project bundle shadows an
//! installed bundle with the same identity id **or** the same namespace, and
//! content changes are republished by explicit refresh via a content
//! fingerprint (see [`crate::app::ProjectScopeRefresh`]). Installing into and
//! removing from this tier is bundle tooling (`crate::bundle_tooling`).

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use hya_bundle::{BundleError, BundleSource, PreparedCatalog, SourceFile};

use crate::app::bundle_registry::BundleRegistryError;

/// One loaded project bundle: its prepared catalog, source directory, and the
/// content digest that feeds the directory fingerprint.
struct LoadedProjectBundle {
    prepared: PreparedCatalog,
    dir: PathBuf,
    content_digest: u64,
}

/// Enumerate immediate non-symlink bundle directories under `dir` (sorted).
///
/// A missing `dir` (`NotFound`) returns an empty list; any other I/O error
/// (such as permission denied or non-directory path) is propagated rather than
/// swallowed. Symlink entries directly under `dir` are rejected to prevent
/// traversal outside `.hya/bundles`.
///
/// # Errors
/// Returns [`ProjectBundleError::Io`] on filesystem failure or
/// [`ProjectBundleError::Bundle`] (`InvalidSourcePath`) on symlink entries.
pub fn list_project_bundle_dirs(dir: &Path) -> Result<Vec<PathBuf>, ProjectBundleError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ProjectBundleError::io(dir, &error)),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| ProjectBundleError::io(dir, &error))?
            .path();
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| ProjectBundleError::io(&path, &error))?;
        if metadata.file_type().is_symlink() {
            return Err(BundleError::InvalidSourcePath {
                source_name: dir.display().to_string(),
                path: path.display().to_string(),
            }
            .into());
        }
        if metadata.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// Load every project bundle under `dir` (one immediate subdirectory per
/// bundle, containing `bundle.yaml` or `bundle.hya.md`).
///
/// Invalid or unreadable sources reject the replacement catalog. A missing
/// root directory is an empty tier; deleting a bundle directory removes it.
///
/// # Errors
/// An invalid or unreadable source rejects the replacement catalog.
pub fn load_project_bundles(dir: &Path) -> Result<(Vec<PreparedCatalog>, u64), ProjectBundleError> {
    let (loaded, fingerprint) = load_project_bundle_dirs(dir)?;
    Ok((
        loaded.into_iter().map(|(prepared, _)| prepared).collect(),
        fingerprint,
    ))
}

/// [`load_project_bundles`] that also returns each bundle's source directory.
pub(crate) fn load_project_bundle_dirs(
    dir: &Path,
) -> Result<(Vec<(PreparedCatalog, PathBuf)>, u64), ProjectBundleError> {
    let bundle_dirs = list_project_bundle_dirs(dir)?;
    if bundle_dirs.is_empty() && !dir.exists() {
        return Ok((Vec::new(), 0));
    }
    let mut loaded: BTreeMap<String, LoadedProjectBundle> = BTreeMap::new();
    for bundle_dir in bundle_dirs {
        let source = directory_source(&bundle_dir)?.ok_or_else(|| {
            BundleRegistryError::BundleRegistryData(format!(
                "project bundle {} has no bundle.yaml or bundle.hya.md",
                bundle_dir.display()
            ))
        })?;
        let content_digest = source_digest(&source);
        let prepared = hya_bundle::prepare_source_via_hook(source)?;
        let [bundle] = prepared.bundles() else {
            return Err(BundleRegistryError::BundleRegistryData(format!(
                "project bundle {} must prepare to exactly one bundle",
                bundle_dir.display()
            ))
            .into());
        };
        let identity = format!("{}@{}", bundle.identity().id, bundle.identity().version);
        loaded.insert(
            identity,
            LoadedProjectBundle {
                prepared,
                dir: bundle_dir,
                content_digest,
            },
        );
    }

    let mut fingerprint = std::collections::hash_map::DefaultHasher::new();
    let mut catalogs = Vec::with_capacity(loaded.len());
    for (identity, bundle) in &loaded {
        identity.hash(&mut fingerprint);
        bundle.content_digest.hash(&mut fingerprint);
    }
    for bundle in loaded.into_values() {
        catalogs.push((bundle.prepared, bundle.dir));
    }
    let mut fingerprint = fingerprint.finish();
    if fingerprint == 0 {
        fingerprint = 1;
    }
    Ok((catalogs, fingerprint))
}

/// The project bundle directory of one Project root: `<root>/.hya/bundles`.
#[must_use]
pub(crate) fn root_bundles_dir(root: &Path) -> PathBuf {
    root.join(".hya/bundles")
}

/// The repository bundle tier, after checking every ancestor against the root.
pub(crate) fn contained_bundle_root(root: &Path) -> std::io::Result<Option<PathBuf>> {
    let directory = root_bundles_dir(root);
    let canonical = match directory.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(canonical
        .starts_with(root.canonicalize()?)
        .then_some(directory))
}

/// Check before reading manifest identity, including the fast pre-prepare path.
pub(crate) fn bundle_manifests_are_local(dir: &Path) -> bool {
    ["bundle.yaml", "bundle.hya.md"].iter().all(|name| {
        match std::fs::symlink_metadata(dir.join(name)) {
            Ok(metadata) => metadata.is_file(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    })
}

/// Load the project bundles of every Project root, in root order.
///
/// Each root contributes `<root>/.hya/bundles` (see [`load_project_bundles`]).
/// The first root wins: a later bundle whose identity id **or** namespace an
/// earlier kept bundle already claims is skipped with a `tracing::warn!`, so
/// the result never carries two bundles with one id or one namespace. The
/// fingerprint changes whenever any root's bundle content or the root list
/// changes.
/// # Errors
/// An invalid or unreadable source rejects the replacement catalog.
pub(crate) fn load_project_bundles_for_roots(
    roots: &[PathBuf],
) -> Result<(Vec<PreparedCatalog>, u64), ProjectBundleError> {
    let (loaded, fingerprint) = load_project_bundle_dirs_for_roots(roots)?;
    Ok((
        loaded.into_iter().map(|(prepared, _)| prepared).collect(),
        fingerprint,
    ))
}

/// [`load_project_bundles_for_roots`] that also returns each bundle's source
/// directory.
pub(crate) fn load_project_bundle_dirs_for_roots(
    roots: &[PathBuf],
) -> Result<(Vec<(PreparedCatalog, PathBuf)>, u64), ProjectBundleError> {
    let mut kept: Vec<(PreparedCatalog, PathBuf)> = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut namespaces = std::collections::BTreeSet::new();
    let mut fingerprint = std::collections::hash_map::DefaultHasher::new();
    for root in roots {
        root.hash(&mut fingerprint);
        let Some(bundle_root) =
            contained_bundle_root(root).map_err(|error| ProjectBundleError::io(root, &error))?
        else {
            continue;
        };
        let (loaded, root_fingerprint) = load_project_bundle_dirs(&bundle_root)?;
        root_fingerprint.hash(&mut fingerprint);
        for (prepared, dir) in loaded {
            let [bundle] = prepared.bundles() else {
                continue;
            };
            let id = bundle.identity().id.clone();
            let namespace = bundle.namespace().to_string();
            if ids.contains(&id) || namespaces.contains(&namespace) {
                tracing::warn!(
                    bundle_id = %id,
                    namespace = %namespace,
                    dir = %dir.display(),
                    "an earlier Project root already provides this project bundle id or namespace; skipped"
                );
                continue;
            }
            ids.insert(id);
            namespaces.insert(namespace);
            kept.push((prepared, dir));
        }
    }
    let mut fingerprint = fingerprint.finish();
    if fingerprint == 0 {
        fingerprint = 1;
    }
    Ok((kept, fingerprint))
}

/// Explicit refresh change detector for the project bundles of `roots`: the root list,
/// every bundle directory's content digest, and every bundle `config.toml`
/// digest (configuration changes models and restarts spawning bundles).
/// Nothing is prepared; equal digests mean [`load_project_bundle_dirs_for_roots`]
/// and the bundles' configuration would load the same.
///
/// Fold the source inputs into `hasher`.
pub(crate) fn project_roots_digest(roots: &[PathBuf], hasher: &mut sha2::Sha256) {
    use sha2::Digest as _;
    for root in roots {
        hasher.update(b"root\0");
        hasher.update(root.as_os_str().as_encoded_bytes());
        let bundle_root = match contained_bundle_root(root) {
            Ok(Some(path)) => path,
            Ok(None) => continue,
            Err(error) => {
                hasher.update(error.to_string());
                continue;
            }
        };
        let dirs = match list_project_bundle_dirs(&bundle_root) {
            Ok(dirs) => dirs,
            Err(error) => {
                hasher.update(error.to_string());
                continue;
            }
        };
        for dir in dirs {
            hasher.update(b"bundle\0");
            hasher.update(dir.as_os_str().as_encoded_bytes());
            match directory_digest(&dir) {
                Ok(digest) => hasher.update(digest.to_le_bytes()),
                Err(error) => {
                    hasher.update(error.to_string());
                    continue;
                }
            }
            match std::fs::read(dir.join(crate::app::bundle_config::BUNDLE_CONFIG_FILE_NAME)) {
                Ok(bytes) => {
                    hasher.update(b"config\0");
                    hasher.update(sha2::Sha256::digest(bytes));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    hasher.update(b"no-config\0")
                }
                Err(error) => hasher.update(error.to_string()),
            }
        }
    }
    // Failed reads are inputs too. The per-source loader reports the error
    // and retains that source; discovery must still visit the other sources.
}

/// Build a [`BundleSource`] from a directory: every regular file below it,
/// keyed by its path relative to the directory (forward slashes), except the
/// user-owned `config.toml` and its lock/temporary siblings. Returns `None`
/// when the directory carries no manifest at its root.
///
/// Rejects any symlink inside `dir` (and verifies canonical containment inside
/// `dir`) so project bundles can never read files outside `.hya/bundles`.
///
/// # Errors
/// A directory or file below `dir` cannot be read, or contains a symlink /
/// path escaping `dir`.
pub fn directory_source(dir: &Path) -> Result<Option<BundleSource>, ProjectBundleError> {
    let root_meta =
        std::fs::symlink_metadata(dir).map_err(|error| ProjectBundleError::io(dir, &error))?;
    if root_meta.file_type().is_symlink() {
        return Err(BundleError::InvalidSourcePath {
            source_name: dir.display().to_string(),
            path: dir.display().to_string(),
        }
        .into());
    }
    let canonical_root =
        std::fs::canonicalize(dir).map_err(|error| ProjectBundleError::io(dir, &error))?;
    let mut files = Vec::new();
    collect_files(dir, &canonical_root, dir, &mut files)?;
    let has_manifest = files
        .iter()
        .any(|(path, _)| path == "bundle.yaml" || path == "bundle.hya.md");
    if !has_manifest {
        return Ok(None);
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(Some(BundleSource::new(
        dir.to_string_lossy().into_owned(),
        files
            .into_iter()
            .map(|(path, bytes)| SourceFile::new(path, bytes))
            .collect(),
    )))
}

fn collect_files(
    root: &Path,
    canonical_root: &Path,
    dir: &Path,
    files: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), ProjectBundleError> {
    let entries = std::fs::read_dir(dir).map_err(|error| ProjectBundleError::io(dir, &error))?;
    for entry in entries {
        let path = entry
            .map_err(|error| ProjectBundleError::io(dir, &error))?
            .path();
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| ProjectBundleError::io(&path, &error))?;
        if metadata.file_type().is_symlink() {
            return Err(BundleError::InvalidSourcePath {
                source_name: root.display().to_string(),
                path: path.display().to_string(),
            }
            .into());
        }
        let canonical_path =
            std::fs::canonicalize(&path).map_err(|error| ProjectBundleError::io(&path, &error))?;
        if !canonical_path.starts_with(canonical_root) {
            return Err(BundleError::InvalidSourcePath {
                source_name: root.display().to_string(),
                path: path.display().to_string(),
            }
            .into());
        }
        if metadata.is_dir() {
            collect_files(root, canonical_root, &path, files)?;
        } else if metadata.is_file()
            && let Ok(relative) = path.strip_prefix(root)
        {
            let keyed = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if crate::app::bundle_config::is_bundle_config_entry(&keyed) {
                continue;
            }
            let bytes =
                std::fs::read(&path).map_err(|error| ProjectBundleError::io(&path, &error))?;
            files.push((keyed, bytes));
        }
    }
    Ok(())
}

/// Stable digest of a sorted [`BundleSource`].
fn source_digest(source: &BundleSource) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for file in source.files() {
        file.path().hash(&mut hasher);
        file.bytes().hash(&mut hasher);
    }
    hasher.finish()
}

/// Stable digest of every bundle file below `dir` (sorted relative path +
/// bytes); the bundle's `config.toml` is excluded like in [`directory_source`].
pub(crate) fn directory_digest(dir: &Path) -> Result<u64, ProjectBundleError> {
    let root_meta =
        std::fs::symlink_metadata(dir).map_err(|error| ProjectBundleError::io(dir, &error))?;
    if root_meta.file_type().is_symlink() {
        return Err(BundleError::InvalidSourcePath {
            source_name: dir.display().to_string(),
            path: dir.display().to_string(),
        }
        .into());
    }
    let canonical_root =
        std::fs::canonicalize(dir).map_err(|error| ProjectBundleError::io(dir, &error))?;
    let mut files = Vec::new();
    collect_files(dir, &canonical_root, dir, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (path, bytes) in &files {
        path.hash(&mut hasher);
        bytes.hash(&mut hasher);
    }
    Ok(hasher.finish())
}

/// Failure managing a project-scope bundle.
#[derive(Debug, thiserror::Error)]
pub enum ProjectBundleError {
    /// A policy failure shared with the user registry (namespace conflict,
    /// downgrade, content conflict, reserved Agent id, or bundle not found).
    #[error(transparent)]
    Registry(#[from] BundleRegistryError),
    /// The bundle sources do not prepare.
    #[error(transparent)]
    Bundle(#[from] BundleError),
    /// The install target exists but is not a project bundle with this id.
    #[error(
        "PROJECT_BUNDLE_DIRECTORY_OCCUPIED: {path} exists and is not a project bundle for {bundle_id}; move or remove it first"
    )]
    DirectoryOccupied {
        /// Occupied directory.
        path: PathBuf,
        /// Bundle id being installed.
        bundle_id: String,
    },
    /// A filesystem operation failed.
    #[error("project bundle {path}: {detail}")]
    Io {
        /// Path the operation touched.
        path: PathBuf,
        /// Underlying error.
        detail: String,
    },
}

impl ProjectBundleError {
    /// A failed filesystem operation on `path`.
    #[must_use]
    pub(crate) fn io(path: &Path, error: &std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            detail: error.to_string(),
        }
    }
}
