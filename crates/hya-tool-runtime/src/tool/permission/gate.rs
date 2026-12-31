//! What a running tool may ask of the permission rules.
use std::{
    any::Any,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;

use super::{Action, Invocation, PermissionError, Resource};

/// The permission rules as one tool call sees them. The engine implements it.
pub trait PermissionGate: Any + Send + Sync {
    /// Allow the action, ask for it, or refuse it.
    fn assert(
        &self,
        action: Action,
        resource: Resource,
    ) -> BoxFuture<'_, Result<(), PermissionError>>;
    /// Checks text typed into a job's terminal like a Bash command, except
    /// that prefix allow rules do not approve it (`Invocation::terminal_input`).
    fn assert_terminal_input(&self, text: String) -> BoxFuture<'_, Result<(), PermissionError>>;
    /// As `assert`, but refuse what would ask.
    fn check_non_interactive<'a>(
        &'a self,
        action: Action,
        resource: &'a Resource,
        invocation: Option<&'a Invocation>,
    ) -> BoxFuture<'a, Result<(), PermissionError>>;
    /// The same rules, with relative patterns resolved against `workdir`.
    fn with_workdir(&self, workdir: PathBuf) -> Arc<dyn PermissionGate>;
    /// Which files under `workdir` a search may open and report.
    fn scan_filter(&self, workdir: &Path, outside: Option<ApprovedOutside>) -> Arc<dyn ScanFilter>;
}

/// A directory outside the project whose search was approved.
#[derive(Clone)]
pub struct ApprovedOutside {
    pub directory: PathBuf,
    /// The project roots. Files in them need no approval of the directory.
    pub roots: Vec<PathBuf>,
}

pub trait ScanFilter: Send + Sync {
    /// Whether the search may use the file. `explicit` marks a file the call
    /// named itself, whose access was asserted before the scan.
    fn allows(&self, path: &Path, canonical: &Path, explicit: bool) -> bool;
    /// Whether every file below `directory` is denied.
    fn denies_subtree(&self, directory: &Path) -> bool;
    /// The same filter under the rules that are in force now.
    fn refreshed(&self) -> Arc<dyn ScanFilter>;
}
