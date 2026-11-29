//! Project-scope bundle installs: `hya bundle install|remove --project` and
//! the server's project bundle routes manage `.hya/bundles` source
//! directories, which the runtime loads as the highest-precedence catalog tier
//! of a registered Project (`hya_app::project_bundles`). They follow the user
//! registry's rules: same-content reinstalls are unchanged, downgrades and
//! namespace takeovers need [`NamespaceInstallPolicy::OverwriteConflicts`],
//! and an install writes into a staging directory first and renames it into
//! place.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hya_app::bundle_registry::{
    BundleInstallAction, BundleRegistryError, InstallScope, NamespaceInstallPolicy,
    check_reserved_agents, plan_install, validate_install_catalog,
};
use hya_app::project_bundles::{ProjectBundleError, directory_source};
use hya_bundle::{Bundle, BundleError, BundleSource, PreparedCatalog, SourceFile};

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
    pub fn prepared(&self) -> &PreparedCatalog {
        &self.prepared
    }

    /// The prepared bundle.
    #[must_use]
    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    /// Bundle identity id.
    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle.identity().id
    }

    /// Bundle identity version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.bundle.identity().version
    }
}

/// Prepare one source set into a [`ProjectBundle`] rooted at `dir`.
fn prepare_project_bundle(
    dir: PathBuf,
    source: BundleSource,
) -> Result<ProjectBundle, ProjectBundleError> {
    let prepared = hya_bundle::prepare_package(source)?;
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

/// Project bundles under `dir`, including unreadable manifest directories.
/// Directories without a manifest are skipped. Readable entries sort by bundle
/// id; unreadable entries sort by directory.
#[must_use]
pub fn project_bundles(dir: &Path) -> Vec<Result<ProjectBundle, UnreadableProjectBundle>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut bundles = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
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
    bundles
}

/// Directory name a fresh install uses for `bundle_id` (`acme/tools` ->
/// `acme__tools`). Bundle ids never contain `__` ambiguity that matters here:
/// an occupied name is refused rather than merged.
#[must_use]
pub fn project_bundle_dir_name(bundle_id: &str) -> String {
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
        .filter(|file| !hya_app::bundle_config::is_bundle_config_entry(file.path()))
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
/// a prepare failure, or [`ProjectBundleError::DirectoryOccupied`]. Under
/// [`NamespaceInstallPolicy::OverwriteConflicts`] a same-version content
/// change replaces the directory instead of failing.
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

    let installed = project_bundles(dir)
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

/// Install `files` as a project bundle under `dir` (usually `.hya/bundles`).
///
/// The sources are written to a staging directory beside `dir` and renamed
/// into place, so the runtime loader never sees a half-written bundle; a
/// replaced directory is restored if the final rename fails. Returns the
/// executed plan; an [`BundleInstallAction::Unchanged`] plan writes nothing.
/// A replaced bundle keeps its existing `config.yml`; incoming sources never
/// write one.
///
/// # Errors
/// Everything [`plan_project_install`] reports, plus filesystem failures.
pub fn install_project_bundle(
    dir: &Path,
    files: Vec<SourceFile>,
    reserved_agent_ids: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectBundleError> {
    let plan = plan_project_install(dir, &files, reserved_agent_ids, policy)?;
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
            .join(hya_app::bundle_config::BUNDLE_CONFIG_FILE_NAME);
        if config.is_file() {
            let preserved = staging.join(hya_app::bundle_config::BUNDLE_CONFIG_FILE_NAME);
            std::fs::copy(&config, &preserved)
                .map_err(|error| ProjectBundleError::io(&config, &error))?;
        }
        Ok(())
    });
    if let Err(error) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }

    let backup = plan
        .target
        .exists()
        .then(|| scratch_path(scratch_parent, "replaced"));
    if let Some(backup) = &backup
        && let Err(error) = std::fs::rename(&plan.target, backup)
    {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ProjectBundleError::io(&plan.target, &error));
    }
    if let Err(error) = std::fs::rename(&staging, &plan.target) {
        if let Some(backup) = &backup {
            let _ = std::fs::rename(backup, &plan.target);
        }
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ProjectBundleError::io(&plan.target, &error));
    }
    if let Some(backup) = &backup {
        std::fs::remove_dir_all(backup).map_err(|error| ProjectBundleError::io(backup, &error))?;
    }
    for loser in &plan.displaced {
        std::fs::remove_dir_all(loser.dir())
            .map_err(|error| ProjectBundleError::io(loser.dir(), &error))?;
    }
    Ok(plan)
}

/// Find the project bundle with `bundle_id` under `dir` without removing it.
///
/// # Errors
/// [`BundleRegistryError::BundleNotFound`] when no valid project bundle has that id.
pub fn find_project_bundle(
    dir: &Path,
    bundle_id: &str,
) -> Result<ProjectBundle, ProjectBundleError> {
    project_bundles(dir)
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
