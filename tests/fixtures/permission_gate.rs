//! Permission answers for tests of crates below the engine, which owns the rules.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;
use hya_tool_runtime::tool::{
    Action, ApprovedOutside, Invocation, PermissionError, PermissionGate, Resource, ScanFilter,
};

/// Allows every request except those for the named resources.
#[derive(Clone)]
pub struct AllowExcept(pub Vec<String>);

/// Allows every request.
pub const ALLOW_ALL: AllowExcept = AllowExcept(Vec::new());

impl PermissionGate for AllowExcept {
    fn assert(
        &self,
        action: Action,
        resource: Resource,
    ) -> BoxFuture<'_, Result<(), PermissionError>> {
        let denied = self.0.contains(&resource.pattern());
        Box::pin(async move {
            if denied {
                return Err(PermissionError::Denied {
                    action,
                    resource,
                    reason: None,
                    feedback: None,
                });
            }
            Ok(())
        })
    }
    fn assert_terminal_input(&self, text: String) -> BoxFuture<'_, Result<(), PermissionError>> {
        self.assert(Action::Bash, Resource::Command(text))
    }
    fn check_non_interactive<'a>(
        &'a self,
        action: Action,
        resource: &'a Resource,
        _: Option<&'a Invocation>,
    ) -> BoxFuture<'a, Result<(), PermissionError>> {
        self.assert(action, resource.clone())
    }
    fn with_workdir(&self, _: PathBuf) -> Arc<dyn PermissionGate> {
        Arc::new(self.clone())
    }
    fn scan_filter(&self, _: &Path, _: Option<ApprovedOutside>) -> Arc<dyn ScanFilter> {
        Arc::new(self.clone())
    }
}

impl ScanFilter for AllowExcept {
    fn allows(&self, path: &Path, _: &Path, _: bool) -> bool {
        !self.0.iter().any(|denied| path == Path::new(denied))
    }
    fn denies_subtree(&self, _: &Path) -> bool {
        false
    }
    fn refreshed(&self) -> Arc<dyn ScanFilter> {
        Arc::new(self.clone())
    }
}
