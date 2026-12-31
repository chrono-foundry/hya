//! `PermissionPlane` as the interface tools use, and its file filter for searches.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;

use super::{
    Action, ApprovedOutside, CompiledPermissionSnapshot, Invocation, Mode, PermissionError,
    PermissionGate, PermissionPlane, Resource, ScanFilter, ScanView, policy::PermissionPolicy,
};

impl PermissionGate for PermissionPlane {
    fn assert(
        &self,
        action: Action,
        resource: Resource,
    ) -> BoxFuture<'_, Result<(), PermissionError>> {
        Box::pin(PermissionPlane::assert(self, action, resource))
    }
    fn assert_terminal_input(&self, text: String) -> BoxFuture<'_, Result<(), PermissionError>> {
        Box::pin(PermissionPlane::assert_terminal_input(self, text))
    }
    fn check_non_interactive<'a>(
        &'a self,
        action: Action,
        resource: &'a Resource,
        invocation: Option<&'a Invocation>,
    ) -> BoxFuture<'a, Result<(), PermissionError>> {
        Box::pin(PermissionPlane::check_non_interactive(
            self, action, resource, invocation,
        ))
    }
    fn with_workdir(&self, workdir: PathBuf) -> Arc<dyn PermissionGate> {
        Arc::new(self.with_permission_workdir(workdir))
    }
    fn scan_filter(&self, workdir: &Path, outside: Option<ApprovedOutside>) -> Arc<dyn ScanFilter> {
        match &self.scan {
            Some(view) => {
                let snapshot = view();
                Arc::new(CompiledScan {
                    view: Arc::clone(view),
                    approved_at: snapshot.generation(),
                    snapshot,
                    workdir: workdir.into(),
                    canonical_workdir: PermissionPolicy::resolve_subject_path(workdir),
                    outside,
                })
            }
            None => Arc::new(DirectScan(self.clone())),
        }
    }
}

/// Follows the compiled rules of a session.
#[derive(Clone)]
struct CompiledScan {
    view: ScanView,
    snapshot: Arc<CompiledPermissionSnapshot>,
    /// The rules under which the call was approved.
    approved_at: u64,
    workdir: PathBuf,
    canonical_workdir: Option<PathBuf>,
    outside: Option<ApprovedOutside>,
}
impl ScanFilter for CompiledScan {
    fn allows(&self, path: &Path, canonical: &Path, explicit: bool) -> bool {
        let rules = &self.snapshot;
        if let Some(ApprovedOutside { directory, roots }) = &self.outside
            && !roots.iter().any(|r| canonical.starts_with(r))
        {
            let dir = canonical.parent().unwrap_or(Path::new("/"));
            if rules.external_directory_mode(directory) == Mode::Deny
                || (dir != directory && rules.external_directory_mode(dir) == Mode::Deny)
            {
                return false;
            }
        }
        match rules.grep_path_mode(
            path,
            Some(canonical),
            &self.workdir,
            self.canonical_workdir.as_deref(),
        ) {
            Mode::Allow => true,
            Mode::Ask => explicit && rules.generation() == self.approved_at,
            Mode::Deny => false,
        }
    }
    fn denies_subtree(&self, directory: &Path) -> bool {
        self.snapshot.denies_grep_subtree(directory, &self.workdir)
    }
    fn refreshed(&self) -> Arc<dyn ScanFilter> {
        Arc::new(Self {
            snapshot: (self.view)(),
            ..self.clone()
        })
    }
}

/// Reads the rules of a plane that no session compiled.
#[derive(Clone)]
struct DirectScan(PermissionPlane);
impl ScanFilter for DirectScan {
    fn allows(&self, path: &Path, canonical: &Path, explicit: bool) -> bool {
        let mode = |p: &Path| {
            self.0.resource_mode_with_policy(
                &self.0.current_policy(),
                &Action::Grep,
                &Resource::Path(p.to_string_lossy().into_owned()),
                false,
                false,
            )
        };
        let named = mode(path);
        if named == Mode::Deny || (path != canonical && mode(canonical) == Mode::Deny) {
            return false;
        }
        named == Mode::Allow || explicit
    }
    fn denies_subtree(&self, _: &Path) -> bool {
        false
    }
    fn refreshed(&self) -> Arc<dyn ScanFilter> {
        Arc::new(self.clone())
    }
}
