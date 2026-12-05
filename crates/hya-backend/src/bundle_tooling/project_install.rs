//! Project-scope bundle installs: `hya bundle install|remove --project` and
//! the server's project bundle routes manage `.hya/bundles` source
//! directories, which the runtime loads as the highest-precedence catalog tier
//! of a registered Project (`crate::app::project_bundles`). They follow the user
//! registry's rules: same-content reinstalls are unchanged, downgrades and
//! namespace takeovers need [`NamespaceInstallPolicy::OverwriteConflicts`],
//! and an install writes into a staging directory first and renames it into
//! place.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::app::bundle_registry::{
    BundleInstallAction, BundleRegistryError, InstallScope, NamespaceInstallPolicy,
    check_reserved_agents, plan_install, validate_install_catalog,
};
use crate::app::project_bundles::{ProjectBundleError, directory_source, list_project_bundle_dirs};
use crate::bundle::prepare::prepare_package;
use crate::bundle::{Bundle, BundleError, BundleSource, PreparedCatalog, SourceFile};

/// One valid project bundle source directory.
#[derive(Clone, Debug)]
pub struct ProjectBundle {
    dir: PathBuf,
    prepared: std::sync::Arc<PreparedCatalog>,
    bundle: Bundle,
}

impl ProjectBundle {
    /// Source directory under `.hya/bundles`.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Prepared single-bundle catalog.
    #[must_use]
    pub(crate) fn prepared(&self) -> &PreparedCatalog {
        &self.prepared
    }

    /// The prepared bundle.
    #[must_use]
    pub(crate) fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    /// Bundle identity id.
    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle.identity().id
    }

    /// Bundle identity version.
    #[must_use]
    pub(crate) fn version(&self) -> &str {
        &self.bundle.identity().version
    }
}

/// Prepare one source set into a [`ProjectBundle`] rooted at `dir`.
fn prepare_project_bundle(
    dir: PathBuf,
    source: BundleSource,
) -> Result<ProjectBundle, ProjectBundleError> {
    let prepared = prepare_package(source)?;
    let [bundle] = prepared.bundles() else {
        return Err(BundleRegistryError::BundleRegistryData(
            "a project bundle must prepare to exactly one bundle".to_string(),
        )
        .into());
    };
    let bundle = bundle.clone();
    Ok(ProjectBundle {
        dir,
        prepared: std::sync::Arc::new(prepared),
        bundle,
    })
}

/// A project directory with a manifest that cannot be read or prepared.
#[derive(Debug)]
pub struct UnreadableProjectBundle {
    /// Source directory, retained even if its identity cannot be read.
    pub dir: PathBuf,
    /// Why preparation failed.
    pub error: ProjectBundleError,
}

/// Enumerate and prepare project bundles under `dir`, propagating root-directory
/// I/O errors instead of swallowing them (`NotFound` returns an empty vector).
///
/// Directories without a manifest are skipped. Readable entries sort by bundle
/// id; unreadable entries sort by directory.
///
/// # Errors
/// Propagates [`list_project_bundle_dirs`] failures (I/O error or top-level symlink).
pub(crate) fn try_project_bundles(
    dir: &Path,
) -> Result<Vec<Result<ProjectBundle, UnreadableProjectBundle>>, ProjectBundleError> {
    let bundle_dirs = list_project_bundle_dirs(dir)?;
    let mut bundles = bundle_dirs
        .into_iter()
        .filter_map(|path| {
            let result = match directory_source(&path) {
                Ok(Some(source)) => prepare_project_bundle(path.clone(), source),
                Ok(None) => return None,
                Err(error) => Err(error),
            };
            Some(result.map_err(|error| UnreadableProjectBundle { dir: path, error }))
        })
        .collect::<Vec<_>>();
    bundles.sort_by(|left, right| match (left, right) {
        (Ok(left), Ok(right)) => {
            (left.bundle_id(), left.dir()).cmp(&(right.bundle_id(), right.dir()))
        }
        (Err(left), Err(right)) => left.dir.cmp(&right.dir),
        (Err(_), Ok(_)) => std::cmp::Ordering::Less,
        (Ok(_), Err(_)) => std::cmp::Ordering::Greater,
    });
    Ok(bundles)
}

/// Project bundles under `dir`, including unreadable manifest directories.
/// If reading `dir` itself fails (other than `NotFound`), surfaces that failure
/// as an unreadable entry for `dir` rather than silently returning empty.
#[must_use]
pub fn project_bundles(dir: &Path) -> Vec<Result<ProjectBundle, UnreadableProjectBundle>> {
    match try_project_bundles(dir) {
        Ok(bundles) => bundles,
        Err(error) => vec![Err(UnreadableProjectBundle {
            dir: dir.to_path_buf(),
            error,
        })],
    }
}

/// Directory name a fresh install uses for `bundle_id` (`acme/tools` ->
/// `acme__tools`). Bundle ids never contain `__` ambiguity that matters here:
/// an occupied name is refused rather than merged.
#[must_use]
pub(crate) fn project_bundle_dir_name(bundle_id: &str) -> String {
    bundle_id.replace('/', "__")
}

/// What [`install_project_bundle`] does (or did) with one bundle.
#[derive(Clone, Debug)]
pub struct ProjectInstallPlan {
    /// The incoming bundle.
    pub incoming: ProjectBundle,
    /// Directory the bundle is (or will be) written to.
    pub target: PathBuf,
    /// Effect on the incoming bundle id.
    pub action: BundleInstallAction,
    /// Project bundles removed because the incoming bundle takes over their
    /// namespace.
    pub displaced: Vec<ProjectBundle>,
    /// Non-fatal post-publication scratch cleanup warnings (the install itself
    /// has already committed cleanly).
    pub cleanup_warnings: Vec<String>,
}

/// Reject any source path that could escape the bundle directory.
fn validate_source_paths(files: &[SourceFile]) -> Result<(), ProjectBundleError> {
    for file in files {
        let path = file.path();
        let unsafe_path = path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..");
        if unsafe_path {
            return Err(BundleError::InvalidSourcePath {
                source_name: "project-install".to_string(),
                path: path.to_string(),
            }
            .into());
        }
    }
    Ok(())
}

/// Drop the user-owned `config.yml` (and its lock/temporary siblings) from
/// incoming sources: it is configuration, never bundle content, so an
/// install neither ships nor overwrites it.
fn without_config_entries(files: &[SourceFile]) -> Vec<SourceFile> {
    files
        .iter()
        .filter(|file| !crate::app::bundle_config::is_bundle_config_entry(file.path()))
        .cloned()
        .collect()
}

/// Decide a project install of `files` into `dir` without writing anything.
///
/// A root-level `config.yml` in `files` is ignored (it is the bundle's
/// user-owned configuration file, not bundle content).
///
/// # Errors
/// Returns the same policy errors the user registry reports
/// ([`BundleRegistryError::NamespaceConflict`], [`BundleRegistryError::BundleDowngradeRequired`],
/// [`BundleRegistryError::BundleContentConflict`], [`BundleRegistryError::BundleAgentIdReserved`]),
/// a prepare failure, an I/O failure reading `dir`, or [`ProjectBundleError::DirectoryOccupied`].
pub fn plan_project_install(
    dir: &Path,
    files: &[SourceFile],
    reserved_agent_ids: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectBundleError> {
    validate_source_paths(files)?;
    let mut incoming = prepare_project_bundle(
        PathBuf::new(),
        BundleSource::new("project-install", without_config_entries(files)),
    )?;
    let bundle_id = incoming.bundle_id().to_string();
    check_reserved_agents(incoming.bundle(), reserved_agent_ids)?;

    let installed = try_project_bundles(dir)?
        .into_iter()
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    let existing = installed
        .iter()
        .find(|bundle| bundle.bundle_id() == bundle_id);
    let plan = plan_install(
        installed
            .iter()
            .map(|bundle| (bundle.bundle(), bundle.prepared().digest())),
        incoming.bundle(),
        incoming.prepared().digest(),
        policy,
        InstallScope::Project,
    )?;

    let target = match existing {
        Some(bundle) => bundle.dir().to_path_buf(),
        None => {
            let target = dir.join(project_bundle_dir_name(&bundle_id));
            if std::fs::symlink_metadata(&target).is_ok() {
                return Err(ProjectBundleError::DirectoryOccupied {
                    path: target,
                    bundle_id,
                });
            }
            target
        }
    };

    validate_install_catalog(
        installed.iter().map(ProjectBundle::bundle),
        Some(bundle_id.as_str()),
        &plan.displaced,
        Some(incoming.bundle()),
    )?;
    let displaced = installed
        .into_iter()
        .filter(|bundle| plan.displaced.iter().any(|id| id == bundle.bundle_id()))
        .collect();

    incoming.dir.clone_from(&target);
    Ok(ProjectInstallPlan {
        incoming,
        target,
        action: plan.action,
        displaced,
        cleanup_warnings: Vec::new(),
    })
}

/// Unique sibling path under `parent` for staging or backups.
fn scratch_path(parent: &Path, label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    parent.join(format!(
        ".bundle-{label}-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn write_files(root: &Path, files: &[SourceFile]) -> Result<(), ProjectBundleError> {
    for file in files {
        let path = root.join(file.path());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ProjectBundleError::io(parent, &error))?;
        }
        std::fs::write(&path, file.bytes())
            .map_err(|error| ProjectBundleError::io(&path, &error))?;
    }
    Ok(())
}

/// Restore moved-aside directories back to their original paths, returning any
/// rollback failures for diagnostic reporting.
fn rollback_moved_dirs(moved: &[(PathBuf, PathBuf)]) -> Vec<String> {
    let mut failures = Vec::new();
    for (original, backup) in moved.iter().rev() {
        if let Err(error) = std::fs::rename(backup, original) {
            failures.push(format!(
                "restore {} from {}: {error}",
                original.display(),
                backup.display()
            ));
        }
    }
    failures
}

/// Install `files` as a project bundle under `dir` (usually `.hya/bundles`).
///
/// The sources are written to a staging directory beside `dir`, any displaced
/// and replaced directories are moved aside into scratch backups before the
/// final rename so any pre-publication failure rolls back cleanly, and
/// post-publication scratch removal failures are reported as
/// [`ProjectInstallPlan::cleanup_warnings`] without failing the committed
/// install.
///
/// # Errors
/// Everything [`plan_project_install`] reports, plus pre-publication filesystem failures.
pub fn install_project_bundle(
    dir: &Path,
    files: Vec<SourceFile>,
    reserved_agent_ids: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectBundleError> {
    let mut plan = plan_project_install(dir, &files, reserved_agent_ids, policy)?;
    if plan.action == BundleInstallAction::Unchanged {
        return Ok(plan);
    }
    let files = without_config_entries(&files);
    std::fs::create_dir_all(dir).map_err(|error| ProjectBundleError::io(dir, &error))?;
    let scratch_parent = dir.parent().unwrap_or(dir);
    let staging = scratch_path(scratch_parent, "staging");
    let staged = write_files(&staging, &files).and_then(|()| {
        let config = plan
            .target
            .join(crate::app::bundle_config::BUNDLE_CONFIG_FILE_NAME);
        if config.is_file() {
            let preserved = staging.join(crate::app::bundle_config::BUNDLE_CONFIG_FILE_NAME);
            std::fs::copy(&config, &preserved)
                .map_err(|error| ProjectBundleError::io(&config, &error))?;
        }
        Ok(())
    });
    if let Err(error) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }

    // Move displaced directories and any existing target aside BEFORE renaming
    // `staging` into `plan.target`, so any failure rolls back completely.
    let mut moved_aside: Vec<(PathBuf, PathBuf)> = Vec::new();
    for loser in &plan.displaced {
        let scratch = scratch_path(scratch_parent, "displaced");
        if let Err(error) = std::fs::rename(loser.dir(), &scratch) {
            let rollback_errs = rollback_moved_dirs(&moved_aside);
            let _ = std::fs::remove_dir_all(&staging);
            return Err(io_with_rollback_detail(loser.dir(), &error, &rollback_errs));
        }
        moved_aside.push((loser.dir().to_path_buf(), scratch));
    }

    if plan.target.exists() {
        let backup = scratch_path(scratch_parent, "replaced");
        if let Err(error) = std::fs::rename(&plan.target, &backup) {
            let rollback_errs = rollback_moved_dirs(&moved_aside);
            let _ = std::fs::remove_dir_all(&staging);
            return Err(io_with_rollback_detail(
                &plan.target,
                &error,
                &rollback_errs,
            ));
        }
        moved_aside.push((plan.target.clone(), backup));
    }

    if let Err(error) = std::fs::rename(&staging, &plan.target) {
        let rollback_errs = rollback_moved_dirs(&moved_aside);
        let _ = std::fs::remove_dir_all(&staging);
        return Err(io_with_rollback_detail(
            &plan.target,
            &error,
            &rollback_errs,
        ));
    }

    // Publication succeeded: `plan.target` is live and displaced dirs are out of
    // `.hya/bundles`. Post-publication scratch deletion errors must NOT fail the
    // already-committed install.
    for (_, scratch) in &moved_aside {
        if let Err(error) = std::fs::remove_dir_all(scratch) {
            plan.cleanup_warnings.push(format!(
                "remove scratch backup {} after install commit: {error}",
                scratch.display()
            ));
        }
    }
    Ok(plan)
}

fn io_with_rollback_detail(
    path: &Path,
    error: &std::io::Error,
    rollback_errs: &[String],
) -> ProjectBundleError {
    let detail = if rollback_errs.is_empty() {
        error.to_string()
    } else {
        format!(
            "{error} (rollback incomplete: {})",
            rollback_errs.join("; ")
        )
    };
    ProjectBundleError::Io {
        path: path.to_path_buf(),
        detail,
    }
}

/// Find the project bundle with `bundle_id` under `dir` without removing it.
///
/// # Errors
/// [`BundleRegistryError::BundleNotFound`] when no valid project bundle has that id,
/// or a filesystem error reading `dir`.
pub(crate) fn find_project_bundle(
    dir: &Path,
    bundle_id: &str,
) -> Result<ProjectBundle, ProjectBundleError> {
    try_project_bundles(dir)?
        .into_iter()
        .filter_map(Result::ok)
        .find(|bundle| bundle.bundle_id() == bundle_id)
        .ok_or_else(|| {
            BundleRegistryError::BundleNotFound {
                bundle_id: bundle_id.to_string(),
            }
            .into()
        })
}

/// Delete the source directory of the project bundle with `bundle_id`.
///
/// # Errors
/// [`BundleRegistryError::BundleNotFound`] when no valid project bundle has that id, or
/// a filesystem failure.
pub fn remove_project_bundle(
    dir: &Path,
    bundle_id: &str,
) -> Result<ProjectBundle, ProjectBundleError> {
    let bundle = find_project_bundle(dir, bundle_id)?;
    std::fs::remove_dir_all(bundle.dir())
        .map_err(|error| ProjectBundleError::io(bundle.dir(), &error))?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn skill_bundle(id: &str, namespace: &str, version: &str) -> Vec<SourceFile> {
        vec![
            SourceFile::new(
                "bundle.yaml",
                format!(
                    "kind: Bundle\nschema_version: 2\nidentity:\n  id: {id}\n  version: {version}\n  publisher: acme\nnamespace: {namespace}\nresources:\n  skills:\n    - id: helper\n      path: skills/helper/SKILL.md\n"
                )
                .into_bytes(),
            ),
            SourceFile::new(
                "skills/helper/SKILL.md",
                format!("---\nname: helper\ndescription: {id} {version}\n---\nBody {version}.\n")
                    .into_bytes(),
            ),
        ]
    }

    #[test]
    fn try_project_bundles_propagates_non_not_found_io_errors() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let not_a_dir = tmp.path().join("file-not-dir");
        std::fs::write(&not_a_dir, b"not a directory").expect("write file");
        let err = try_project_bundles(&not_a_dir).expect_err("non-directory must error");
        assert!(matches!(err, ProjectBundleError::Io { .. }));
        // `project_bundles` surfaces the root error instead of silently returning empty.
        let list = project_bundles(&not_a_dir);
        assert_eq!(list.len(), 1);
        assert!(list[0].is_err());
    }

    #[test]
    fn install_replaces_and_displaces_atomically_with_clean_scratch_removal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundles_dir = tmp.path().join(".hya/bundles");

        // Install v1 under namespace `ns`.
        let first = install_project_bundle(
            &bundles_dir,
            skill_bundle("acme/old", "ns", "1.0.0"),
            &[],
            NamespaceInstallPolicy::DenyConflicts,
        )
        .expect("install old");
        assert!(first.target.is_dir());
        assert!(first.cleanup_warnings.is_empty());

        // Overwrite with `acme/new` taking over namespace `ns`.
        let second = install_project_bundle(
            &bundles_dir,
            skill_bundle("acme/new", "ns", "1.0.0"),
            &[],
            NamespaceInstallPolicy::OverwriteConflicts,
        )
        .expect("take over namespace");
        assert!(second.target.is_dir());
        assert!(!first.target.exists(), "displaced bundle must be gone");
        assert!(second.cleanup_warnings.is_empty());
        assert_eq!(second.displaced.len(), 1);

        // No orphaned `.bundle-*` scratch directories remain beside `.hya/bundles`.
        let scratch_leftovers: Vec<_> = std::fs::read_dir(tmp.path().join(".hya"))
            .expect("read .hya")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".bundle-"))
            .collect();
        assert!(scratch_leftovers.is_empty());
    }
}
