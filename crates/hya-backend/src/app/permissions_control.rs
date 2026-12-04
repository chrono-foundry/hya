use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::{ScopeKey, SessionEngine};
use crate::server::{PermissionsControl, ProjectTrustView, RulePermission, StoredRuleView};
use hya_tool::{Action, ProjectTrust, format_rule_for_grant};

use crate::app::config::{self, PermissionRuleScope, RuleBucket, StoredPermissionRule};
use crate::app::runtime_extensions_refresh::RuntimeExtensionsRefresh;

pub(crate) struct PermissionsManager {
    engine: Arc<SessionEngine>,
    refresh: Arc<RuntimeExtensionsRefresh>,
}

impl PermissionsManager {
    pub(crate) fn new(engine: Arc<SessionEngine>, refresh: Arc<RuntimeExtensionsRefresh>) -> Self {
        Self { engine, refresh }
    }

    fn config(&self) -> &Path {
        self.refresh.catalogs.installed().config_file()
    }
}

fn diagnostic(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn saved_rule(row: StoredPermissionRule) -> StoredRuleView {
    let permission = match row.bucket {
        RuleBucket::Allow => RulePermission::Allow,
        RuleBucket::Ask => RulePermission::Ask,
        RuleBucket::Deny => RulePermission::Deny,
    };
    StoredRuleView {
        id: row.id,
        permission,
        project_path: match row.scope {
            PermissionRuleScope::Global => None,
            PermissionRuleScope::Project(path) => Some(path),
        },
        rule: row.rule,
    }
}

#[async_trait::async_trait]
impl PermissionsControl for PermissionsManager {
    fn get_project_trust(&self, path: &Path) -> Result<ProjectTrustView, String> {
        let snapshot = self
            .refresh
            .catalogs
            .permissions_snapshot()
            .map_err(diagnostic)?;
        let view = config::permissions_file::inspect_trust_snapshot(&snapshot, path)
            .map_err(diagnostic)?;
        Ok(ProjectTrustView {
            canonical_path: view.canonical_path,
            trust: view.trust,
            detected_artifacts: view.detected_artifacts,
        })
    }

    async fn set_project_trust(&self, path: &Path, trust: ProjectTrust) -> Result<PathBuf, String> {
        let store = self.engine.store();
        let projects = store
            .list_projects()
            .await
            .map_err(|error| error.to_string())?;
        let canonical = config::permissions_file::canonical_path(path)
            .map_err(|error| format!("resolve {}: {error}", path.display()))?;
        config::set_project_trust(self.config(), &canonical, trust).map_err(diagnostic)?;
        self.engine.invalidate_catalog_inputs();
        self.refresh
            .catalogs
            .refresh_permission_slots()
            .await
            .map_err(diagnostic)?;
        let runtime = self.engine.runtime_registry();
        for key in runtime.scope_keys() {
            if let ScopeKey::Directory(dir) = &key
                && config::permissions_file::canonical_path(dir)
                    .is_ok_and(|dir| dir.starts_with(&canonical))
            {
                runtime.drop_scope(&key);
            }
        }
        for row in projects {
            let project = row.project;
            let roots: Vec<PathBuf> = project.roots.into_iter().map(PathBuf::from).collect();
            if roots.iter().any(|root| {
                config::permissions_file::canonical_path(root)
                    .is_ok_and(|root| root.starts_with(&canonical) || canonical.starts_with(&root))
            }) {
                self.engine.invalidate_catalog_scope(project.id);
            }
        }
        Ok(canonical)
    }

    fn list_rules(&self) -> Result<Vec<StoredRuleView>, String> {
        Ok(config::list_permission_rules(self.config())
            .map_err(diagnostic)?
            .into_iter()
            .map(saved_rule)
            .collect())
    }

    async fn add_grant(
        &self,
        project_root: Option<&Path>,
        action: Action,
        pattern: &str,
    ) -> Result<(), String> {
        let subject = if action == Action::ExternalDirectory {
            pattern.strip_suffix("/*").unwrap_or(pattern)
        } else {
            pattern
        };
        if subject.is_empty() && action != Action::ExternalDirectory
            || subject.contains('*')
            || subject.trim() != subject
            || (action == Action::Bash && subject.starts_with("re:"))
            || (action == Action::WebFetch && subject.starts_with("domain:"))
        {
            return Err(
                "this subject cannot be saved as an exact permission rule; choose Allow Once"
                    .into(),
            );
        }
        let rule = format_rule_for_grant(action, pattern);
        config::add_permission_rule(self.config(), project_root, RuleBucket::Allow, &rule)
            .map_err(diagnostic)?;
        self.engine.invalidate_catalog_inputs();
        self.refresh
            .catalogs
            .refresh_permission_slots()
            .await
            .map_err(diagnostic)
    }

    async fn add_remembered_grant(
        &self,
        project_root: Option<&Path>,
        action: Action,
        rule: &str,
        pattern: &str,
    ) -> Result<(), String> {
        config::add_remembered_rule(self.config(), project_root, action, rule, pattern)
            .map_err(diagnostic)?;
        self.engine.invalidate_catalog_inputs();
        self.refresh
            .catalogs
            .refresh_permission_slots()
            .await
            .map_err(diagnostic)
    }

    async fn delete_rule(&self, id: &str) -> Result<bool, String> {
        let Some(row) = config::list_permission_rules(self.config())
            .map_err(diagnostic)?
            .into_iter()
            .find(|row| row.id == id)
        else {
            return Ok(false);
        };
        let removed = row.remove(self.config()).map_err(diagnostic)?;
        self.engine.invalidate_catalog_inputs();
        self.refresh
            .catalogs
            .refresh_permission_slots()
            .await
            .map_err(diagnostic)?;
        Ok(removed)
    }
}
