//! Application-owned persistence for Project trust and permission rules.

use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use hya_tool::{Action, ProjectTrust, ProjectTrustStatus};

/// Stored trust decision and repository artifacts visible before opening a Project.
pub struct ProjectTrustView {
    /// Canonical directory on the backend.
    pub canonical_path: PathBuf,
    /// Recorded decision, absent if undecided.
    pub trust: ProjectTrustStatus,
    /// Existing repository-relative artifact paths.
    pub detected_artifacts: Vec<String>,
}

/// One user-local permission rule.
pub struct StoredRuleView {
    /// Stable rule ID.
    pub id: String,
    /// Canonical directory when scoped to a Project.
    pub project_path: Option<PathBuf>,
    /// Rule effect.
    pub permission: hya_api::v2::RulePermission,
    /// Exact Claude Code rule text.
    pub rule: String,
}

/// User-local permissions storage supplied by the application.
///
/// Async methods return boxed futures with only late-bound lifetimes: the empty
/// parameter environment lets rustc cache the `Send` proofs of their bodies.
pub trait PermissionsControl: Send + Sync {
    /// Read the recorded decision and detect repository artifacts.
    fn get_project_trust(&self, path: &Path) -> Result<ProjectTrustView, String>;

    /// Record a decision and refresh affected Project scopes.
    fn set_project_trust<'a>(
        &'a self,
        path: &'a Path,
        trust: ProjectTrust,
    ) -> BoxFuture<'a, Result<PathBuf, String>>;

    /// List all rules in the active permissions file.
    fn list_rules(&self) -> Result<Vec<StoredRuleView>, String>;

    /// Save and activate an allow rule for a concrete permission subject.
    fn add_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;

    /// Save a grouped selector with its original matching semantics.
    fn add_remembered_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        rule: &'a str,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;

    /// Remove a rule by ID and refresh live policy slots.
    fn delete_rule<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>>;
}
