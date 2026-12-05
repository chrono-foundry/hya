//! Project-scope bundle installs under `.hya/bundles`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::app::bundle_config::{BUNDLE_CONFIG_FILE_NAME, is_bundle_config_entry};
use crate::app::bundle_registry::{
    BundleInstallAction, BundleRegistryError, InstallScope, NamespaceInstallPolicy,
    check_reserved_agents, plan_install, validate_install_catalog,
};
use crate::app::project_bundles::{ProjectBundleError, directory_source, list_project_bundle_dirs};
use crate::bundle::prepare::prepare_package;
use crate::bundle::{Bundle, BundleError, BundleSource, PreparedCatalog, SourceFile};

#[derive(Clone, Debug)]
pub struct ProjectBundle {
    dir: PathBuf,
    prepared: Arc<PreparedCatalog>,
    bundle: Bundle,
}
#[derive(Debug)]
pub struct UnreadableProjectBundle {
    pub dir: PathBuf,
    pub error: ProjectBundleError,
}
#[derive(Clone, Debug)]
pub struct ProjectInstallPlan {
    pub incoming: ProjectBundle,
    pub target: PathBuf,
    pub action: BundleInstallAction,
    pub displaced: Vec<ProjectBundle>,
    pub cleanup_warnings: Vec<String>,
}

impl ProjectBundle {
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub(crate) fn prepared(&self) -> &PreparedCatalog {
        &self.prepared
    }
    pub(crate) fn bundle(&self) -> &Bundle {
        &self.bundle
    }
    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle.identity().id
    }
    pub(crate) fn version(&self) -> &str {
        &self.bundle.identity().version
    }
}

fn pio<T>(p: &Path, r: std::io::Result<T>) -> Result<T, ProjectBundleError> {
    r.map_err(|e| ProjectBundleError::io(p, &e))
}
fn prepare_one(dir: PathBuf, src: BundleSource) -> Result<ProjectBundle, ProjectBundleError> {
    let prepared = prepare_package(src)?;
    let [b] = prepared.bundles() else {
        return Err(BundleRegistryError::BundleRegistryData(
            "project bundle must have 1 bundle".into(),
        )
        .into());
    };
    Ok(ProjectBundle {
        dir,
        bundle: b.clone(),
        prepared: Arc::new(prepared),
    })
}
pub(crate) fn try_project_bundles(
    dir: &Path,
) -> Result<Vec<Result<ProjectBundle, UnreadableProjectBundle>>, ProjectBundleError> {
    let mut out: Vec<_> = list_project_bundle_dirs(dir)?
        .into_iter()
        .filter_map(|p| match directory_source(&p) {
            Ok(Some(s)) => Some(
                prepare_one(p.clone(), s)
                    .map_err(|error| UnreadableProjectBundle { dir: p, error }),
            ),
            Ok(None) => None,
            Err(error) => Some(Err(UnreadableProjectBundle { dir: p, error })),
        })
        .collect();
    out.sort_by(|a, b| match (a, b) {
        (Ok(l), Ok(r)) => (l.bundle_id(), l.dir()).cmp(&(r.bundle_id(), r.dir())),
        (Err(l), Err(r)) => l.dir.cmp(&r.dir),
        (Err(_), Ok(_)) => std::cmp::Ordering::Less,
        (Ok(_), Err(_)) => std::cmp::Ordering::Greater,
    });
    Ok(out)
}
#[must_use]
pub fn project_bundles(dir: &Path) -> Vec<Result<ProjectBundle, UnreadableProjectBundle>> {
    try_project_bundles(dir).unwrap_or_else(|error| {
        vec![Err(UnreadableProjectBundle {
            dir: dir.into(),
            error,
        })]
    })
}
fn without_config(files: &[SourceFile]) -> Vec<SourceFile> {
    files
        .iter()
        .filter(|f| !is_bundle_config_entry(f.path()))
        .cloned()
        .collect()
}
pub fn plan_project_install(
    dir: &Path,
    files: &[SourceFile],
    reserved: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectBundleError> {
    for f in files {
        let p = f.path();
        if p.is_empty()
            || p.starts_with('/')
            || p.contains('\\')
            || p.split('/').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(BundleError::InvalidSourcePath {
                source_name: "project-install".into(),
                path: p.into(),
            }
            .into());
        }
    }
    let mut incoming = prepare_one(
        PathBuf::new(),
        BundleSource::new("project-install", without_config(files)),
    )?;
    let id = incoming.bundle_id().to_string();
    check_reserved_agents(incoming.bundle(), reserved)?;
    let inst: Vec<_> = try_project_bundles(dir)?
        .into_iter()
        .filter_map(Result::ok)
        .collect();
    let plan = plan_install(
        inst.iter().map(|b| (b.bundle(), b.prepared().digest())),
        incoming.bundle(),
        incoming.prepared().digest(),
        policy,
        InstallScope::Project,
    )?;
    let target = match inst.iter().find(|b| b.bundle_id() == id) {
        Some(b) => b.dir().to_path_buf(),
        None => {
            let t = dir.join(id.replace('/', "__"));
            if fs::symlink_metadata(&t).is_ok() {
                return Err(ProjectBundleError::DirectoryOccupied {
                    path: t,
                    bundle_id: id,
                });
            }
            t
        }
    };
    validate_install_catalog(
        inst.iter().map(ProjectBundle::bundle),
        Some(&id),
        &plan.displaced,
        Some(incoming.bundle()),
    )?;
    let displaced = inst
        .into_iter()
        .filter(|b| plan.displaced.iter().any(|d| d == b.bundle_id()))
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
fn scratch(parent: &Path, lbl: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    parent.join(format!(
        ".bundle-{lbl}-{}-{ns}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}
pub fn install_project_bundle(
    dir: &Path,
    files: Vec<SourceFile>,
    reserved: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectBundleError> {
    let mut plan = plan_project_install(dir, &files, reserved, policy)?;
    if plan.action == BundleInstallAction::Unchanged {
        return Ok(plan);
    }
    pio(dir, fs::create_dir_all(dir))?;
    let (parent, staging) = (
        dir.parent().unwrap_or(dir),
        scratch(dir.parent().unwrap_or(dir), "staging"),
    );
    let staged: Result<(), ProjectBundleError> = (|| {
        for f in without_config(&files) {
            let p = staging.join(f.path());
            if let Some(par) = p.parent() {
                pio(par, fs::create_dir_all(par))?;
            }
            pio(&p, fs::write(&p, f.bytes()))?;
        }
        let cfg = plan.target.join(BUNDLE_CONFIG_FILE_NAME);
        if cfg.is_file() {
            pio(&cfg, fs::copy(&cfg, staging.join(BUNDLE_CONFIG_FILE_NAME)))?;
        }
        Ok(())
    })();
    if let Err(e) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let rollback = |p: &Path, e: &std::io::Error, moved: &[(PathBuf, PathBuf)]| {
        let errs: Vec<_> = moved
            .iter()
            .rev()
            .filter_map(|(o, b)| {
                fs::rename(b, o)
                    .err()
                    .map(|r| format!("restore {}: {r}", o.display()))
            })
            .collect();
        let _ = fs::remove_dir_all(&staging);
        ProjectBundleError::Io {
            path: p.into(),
            detail: if errs.is_empty() {
                e.to_string()
            } else {
                format!("{e} (rollback: {})", errs.join("; "))
            },
        }
    };
    let mut swap: Vec<_> = plan
        .displaced
        .iter()
        .map(|b| (b.dir().to_path_buf(), "displaced"))
        .collect();
    if plan.target.exists() {
        swap.push((plan.target.clone(), "replaced"));
    }
    for (orig, lbl) in swap {
        let bak = scratch(parent, lbl);
        if let Err(e) = fs::rename(&orig, &bak) {
            return Err(rollback(&orig, &e, &moved));
        }
        moved.push((orig, bak));
    }
    if let Err(e) = fs::rename(&staging, &plan.target) {
        return Err(rollback(&plan.target, &e, &moved));
    }
    for (_, bak) in &moved {
        if let Err(e) = fs::remove_dir_all(bak) {
            plan.cleanup_warnings
                .push(format!("remove {}: {e}", bak.display()));
        }
    }
    Ok(plan)
}
pub(crate) fn find_project_bundle(
    dir: &Path,
    id: &str,
) -> Result<ProjectBundle, ProjectBundleError> {
    try_project_bundles(dir)?
        .into_iter()
        .filter_map(Result::ok)
        .find(|b| b.bundle_id() == id)
        .ok_or_else(|| {
            BundleRegistryError::BundleNotFound {
                bundle_id: id.into(),
            }
            .into()
        })
}
pub fn remove_project_bundle(dir: &Path, id: &str) -> Result<ProjectBundle, ProjectBundleError> {
    let b = find_project_bundle(dir, id)?;
    pio(b.dir(), fs::remove_dir_all(b.dir()))?;
    Ok(b)
}
