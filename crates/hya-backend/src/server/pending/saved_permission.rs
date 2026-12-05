use std::sync::Arc;

use crate::store::{SavedPermission, SessionStore, StoreError};
use crate::tool::{Action, GrantScope, PermissionPlane, RememberScope};

/// `saved_permission.project_id` of rows that apply to every session: the
/// legacy action-wide and exact invocation grants.
pub(crate) const GLOBAL_PROJECT: &str = "global";

#[derive(Clone)]
pub(crate) struct SavedPermissions {
    store: SessionStore,
    mutation: Arc<tokio::sync::Mutex<()>>,
}

impl SavedPermissions {
    #[must_use]
    pub fn new(store: SessionStore) -> Self {
        Self {
            store,
            mutation: Arc::default(),
        }
    }

    pub(crate) async fn list(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<SavedPermission>, StoreError> {
        self.store.list_saved_permissions(project_id).await
    }

    /// Delete a grant and remove it from the live permission plane.
    pub(crate) async fn remove(&self, id: &str, plane: &PermissionPlane) -> Result<(), StoreError> {
        let _mutation = self.mutation.lock().await;
        if let Some(row) = self.store.saved_permission(id).await? {
            self.store.remove_saved_permission(id).await?;
            uninstall(plane, &row).await;
        }
        Ok(())
    }

    pub(super) async fn remember_group(
        &self,
        request: &str,
        remember: &RememberScope,
        kind: &str,
        pattern: &str,
        plane: Option<&PermissionPlane>,
    ) -> Result<(), StoreError> {
        let project = saved_project(remember);
        self.save(
            format!("psv_selector_{request}"),
            project,
            Action::custom(kind),
            pattern.to_owned(),
            plane,
        )
        .await
    }

    pub(super) async fn remember_exact(
        &self,
        request: &str,
        remember: &RememberScope,
        action: Action,
        pattern: &str,
        plane: Option<&PermissionPlane>,
    ) -> Result<(), StoreError> {
        let project = saved_project(remember);
        self.save(
            format!("psv_group_{request}"),
            project,
            action,
            pattern.to_owned(),
            plane,
        )
        .await
    }

    /// Persist an "allow always" reply. Legacy and exact grants are stored
    /// under [`GLOBAL_PROJECT`]; a Project-scoped grant (ADR-0026) under its
    /// Project; a session-scoped grant is not persisted.
    pub(crate) async fn remember(
        &self,
        request_id: &str,
        action: Action,
        remember: &RememberScope,
        plane: Option<&PermissionPlane>,
    ) -> Result<(), StoreError> {
        let Some((project_id, resource)) = saved_row(remember) else {
            if let Some(plane) = plane
                && let RememberScope::Scoped {
                    scope: Some(scope),
                    pattern,
                } = remember
            {
                let _mutation = self.mutation.lock().await;
                plane.grant_scoped(scope.clone(), action, pattern).await;
            }
            return Ok(());
        };
        self.save(
            format!("psv_{request_id}"),
            project_id,
            action,
            resource,
            plane,
        )
        .await
    }

    async fn save(
        &self,
        id: String,
        project_id: String,
        action: Action,
        resource: String,
        plane: Option<&PermissionPlane>,
    ) -> Result<(), StoreError> {
        let _mutation = self.mutation.lock().await;
        let entry = SavedPermission {
            id,
            project_id,
            action: action_name(action),
            resource,
            time_created_ms: None,
        };
        self.store.save_permission(&entry).await?;
        if let Some(plane) = plane {
            install(plane, &entry).await;
        }
        Ok(())
    }
}

/// `(project_id, resource)` a remembered grant is saved under, or `None` when
/// it lasts only for its session (or its plane).
pub(crate) fn saved_row(remember: &RememberScope) -> Option<(String, String)> {
    match remember {
        RememberScope::Scoped {
            pattern,
            scope: Some(GrantScope::Project(project)),
        } => Some((project.clone(), pattern.clone())),
        RememberScope::Scoped { .. } => None,
        RememberScope::LegacyAction | RememberScope::Exact(_) => {
            Some((GLOBAL_PROJECT.to_string(), remember.pattern().to_string()))
        }
    }
}

/// Global or Project scope for a standalone grouped approval.
fn saved_project(remember: &RememberScope) -> String {
    saved_row(remember).map_or_else(|| GLOBAL_PROJECT.to_owned(), |(project, _)| project)
}

pub(crate) fn is_group_rule(row: &SavedPermission) -> bool {
    row.id.starts_with("psv_group_")
        || row.id.starts_with("psv_selector_")
        || (row.action == "externaldirectory" && row.resource != "*")
}

fn selector_scope(row: &SavedPermission) -> Option<GrantScope> {
    let normalized = row.id.starts_with("psv_selector_");
    (normalized || row.id.starts_with("psv_group_"))
        .then(|| crate::tool::permission_batch::saved_selector_scope(&row.project_id, normalized))
}

/// Install one saved row on `plane`: global rows for every session, Project
/// rows only for that Project's sessions. Returns whether the action parsed.
pub(crate) async fn install(plane: &PermissionPlane, row: &SavedPermission) -> bool {
    let Some(action) = parse_action(&row.action) else {
        return false;
    };
    if let Some(scope) = selector_scope(row) {
        plane.grant_scoped(scope, action, &row.resource).await;
    } else if row.project_id == GLOBAL_PROJECT {
        plane.grant_saved(action, &row.resource).await;
    } else {
        plane
            .grant_scoped(
                GrantScope::Project(row.project_id.clone()),
                action,
                &row.resource,
            )
            .await;
    }
    true
}

/// Revoke one saved row from `plane` (inverse of [`install`]).
pub(crate) async fn uninstall(plane: &PermissionPlane, row: &SavedPermission) {
    let Some(action) = parse_action(&row.action) else {
        return;
    };
    if let Some(scope) = selector_scope(row) {
        plane.revoke_scoped(&scope, action, &row.resource).await;
    } else if row.project_id == GLOBAL_PROJECT {
        plane.revoke_saved(action, &row.resource).await;
    } else {
        plane
            .revoke_scoped(
                &GrantScope::Project(row.project_id.clone()),
                action,
                &row.resource,
            )
            .await;
    }
}

pub(super) fn action_name(action: Action) -> String {
    serde_json::to_value(action)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_string())
}

/// Parse a saved row's action name back into an [`Action`].
pub(crate) fn parse_action(name: &str) -> Option<Action> {
    serde_json::from_value(serde_json::Value::String(name.to_owned())).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::time::Duration;

    use crate::store::{SavedPermission, SessionStore};
    use crate::tool::{
        Action, AskRequest, GrantScope, PermissionPlane, PermissionRules, RememberScope, Resource,
    };
    use hya_native_v3_wire::domain::SessionId;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::super::permission::{PermissionReply, PermissionRequests};
    use super::saved_row;

    const DIR: &str = "/outside/a/*";

    fn project(id: &str) -> GrantScope {
        GrantScope::Project(id.to_string())
    }

    /// Ask `ExternalDirectory` for [`DIR`] on `plane` through a spawned
    /// [`PermissionRequests`] bridge, reply `reply` to it, and return whether
    /// it asked at all.
    async fn ask_and_reply(
        requests: &PermissionRequests,
        plane: &PermissionPlane,
        session: SessionId,
        reply: PermissionReply,
    ) -> bool {
        ask_and_reply_for(requests, plane, session, DIR, reply).await
    }

    /// [`ask_and_reply`] for the resource `dir` instead of [`DIR`].
    async fn ask_and_reply_for(
        requests: &PermissionRequests,
        plane: &PermissionPlane,
        session: SessionId,
        dir: &'static str,
        reply: PermissionReply,
    ) -> bool {
        let mut events = requests.subscribe();
        let mut task = {
            let plane = plane.clone();
            tokio::spawn(async move {
                plane
                    .assert(Action::ExternalDirectory, Resource::Path(dir.to_string()))
                    .await
            })
        };
        tokio::select! {
            result = &mut task => {
                result.unwrap().unwrap();
                false
            }
            asked = tokio::time::timeout(Duration::from_secs(2), events.recv()) => {
                let Ok(Ok(event)) = asked else {
                    panic!("expected a permission request event");
                };
                let crate::server::pending::PendingEvent::PermissionRequested(view) = event else {
                    panic!("expected a permission request");
                };
                let id = view.id;
                assert!(requests.reply(session, &id, reply, None, None).await.is_ok_and(|applied| applied));
                let _result = task.await.unwrap();
                true
            }
        }
    }

    fn bridge(
        store: &SessionStore,
    ) -> (
        PermissionPlane,
        PermissionRequests,
        crate::server::state::ServerHandlers,
    ) {
        let (plane, rx): (PermissionPlane, UnboundedReceiver<AskRequest>) =
            PermissionPlane::new(PermissionRules::default());
        let owner = crate::server::state::ServerHandlers::default();
        let requests = PermissionRequests::spawn(rx, store.clone(), None, &owner);
        (plane, requests, owner)
    }

    #[tokio::test]
    async fn normalized_builtins_never_authorize_custom_actions_with_the_same_name() {
        use crate::store::SavedPermission;
        use crate::tool::{
            Invocation, Mode, PermissionModel, PermissionPolicy, PermissionRuleSpec,
        };

        let (plane, _) = PermissionPlane::new(PermissionRules::default());
        let dir = std::env::current_dir().unwrap();
        let session = SessionId::new();
        let compiled = plane
            .with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap())
            .for_session(session)
            .with_permission_workdir(dir.clone())
            .compile_for_session(
                &[],
                &[],
                |_| (0, PermissionModel::Default, None),
                |path| crate::tool::project_scope::resolve_path(path).ok(),
            );
        let web = Invocation::tool("webfetch", Mode::Ask).with_resource(
            Action::WebFetch,
            Resource::Url("https://hya.test/docs".into()),
        );
        for (kind, pattern, builtin) in [
            (
                "bash_simple",
                "git status *",
                Invocation::command("bash", "git status --short"),
            ),
            ("webfetch_origin", "https://hya.test/*", web),
        ] {
            let row = SavedPermission {
                id: format!("psv_selector_{kind}"),
                project_id: "global".into(),
                action: kind.into(),
                resource: pattern.into(),
                time_created_ms: None,
            };
            assert!(super::install(&plane, &row).await);
            assert_eq!(compiled().1.evaluate_invocation(&builtin).mode, Mode::Allow);
            let custom = Invocation::tool("bundle-probe", Mode::Ask)
                .with_resource(Action::custom(kind), Resource::Command(pattern.into()));
            assert_eq!(compiled().1.evaluate_invocation(&custom).mode, Mode::Ask);
            assert!(
                plane
                    .check_non_interactive(
                        Action::custom(kind),
                        &Resource::Command(pattern.into()),
                        None
                    )
                    .await
                    .is_err()
            );
            super::uninstall(&plane, &row).await;
            assert_eq!(compiled().1.evaluate_invocation(&builtin).mode, Mode::Ask);
        }
    }

    #[tokio::test]
    async fn allow_always_persists_project_grants_and_keeps_legacy_global() {
        assert_eq!(
            saved_row(&RememberScope::LegacyAction),
            Some(("global".to_string(), "*".to_string()))
        );
        assert_eq!(
            saved_row(&RememberScope::Scoped {
                pattern: DIR.to_string(),
                scope: None,
            }),
            None
        );

        let store = SessionStore::connect_memory().await.unwrap();
        let (plane, requests, _owner) = bridge(&store);
        let session = SessionId::new();
        let scoped = plane
            .for_session(session)
            .with_grant_scope(project("prj_a"));

        assert!(ask_and_reply(&requests, &scoped, session, PermissionReply::Always).await);

        let rows = store.list_saved_permissions(None).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project_id, "prj_a");
        assert_eq!(rows[0].action, "externaldirectory");
        assert_eq!(rows[0].resource, DIR);
    }

    #[tokio::test]
    async fn session_scoped_allow_always_is_not_persisted() {
        let store = SessionStore::connect_memory().await.unwrap();
        let (plane, requests, _owner) = bridge(&store);
        let session = SessionId::new();
        let temporary = plane.for_session(session);

        assert!(ask_and_reply(&requests, &temporary, session, PermissionReply::Always).await);
        assert!(store.list_saved_permissions(None).await.unwrap().is_empty());
        assert!(
            !ask_and_reply(&requests, &temporary, session, PermissionReply::Once).await,
            "the session itself remembers the grant"
        );
        let other = SessionId::new();
        assert!(
            ask_and_reply(
                &requests,
                &plane.for_session(other),
                other,
                PermissionReply::Once
            )
            .await,
            "another session asks again"
        );
    }

    #[tokio::test]
    async fn legacy_sqlite_rows_keep_their_single_call_decisions_in_compiled_snapshots() {
        use crate::tool::{Invocation, Mode, PermissionPolicy, PermissionRuleSpec};

        let store = SessionStore::connect_memory().await.unwrap();
        let (plane, requests, _owner) = bridge(&store);
        for (id, project_id, action, resource) in [
            ("psv_command", "global", "bash", "git status"),
            (
                "psv_project_web",
                "prj_a",
                "webfetch",
                "https://example.test/docs",
            ),
        ] {
            store
                .save_permission(&SavedPermission {
                    id: id.into(),
                    project_id: project_id.into(),
                    action: action.into(),
                    resource: resource.into(),
                    time_created_ms: None,
                })
                .await
                .unwrap();
        }
        assert_eq!(requests.restore_saved(&plane, false).await.unwrap(), 2);
        let plane = plane.with_policy(
            PermissionPolicy::compile(PermissionRuleSpec {
                deny: vec!["Bash(git push *)".into()],
                ..Default::default()
            })
            .unwrap(),
        );
        let invocation = |url: &str| {
            Invocation::tool("webfetch", Mode::Ask)
                .with_resource(Action::WebFetch, Resource::Url(url.into()))
        };
        for (project_id, web) in [("prj_a", Mode::Allow), ("prj_b", Mode::Ask)] {
            let compiled = plane
                .with_permission_workdir(std::env::current_dir().unwrap())
                .for_session(SessionId::new())
                .with_grant_scope(project(project_id))
                .compile_for_session(&[], &[], |mode| (0, mode, None), |_| None);
            let (_, snapshot) = compiled();
            for (call, expected) in [
                (Invocation::command("bash", "git status"), Mode::Allow),
                (Invocation::command("bash", "git status --short"), Mode::Ask),
                (Invocation::command("bash", "git push origin"), Mode::Deny),
                (invocation("https://example.test/docs"), web),
                (invocation("https://example.test/other"), Mode::Ask),
            ] {
                assert_eq!(
                    snapshot.evaluate_invocation(&call).mode,
                    expected,
                    "{project_id}"
                );
            }
        }
    }

    #[tokio::test]
    async fn restore_installs_project_rows_for_that_project_only_and_remove_revokes() {
        let store = SessionStore::connect_memory().await.unwrap();
        for (id, project_id) in [("psv_a", "prj_a"), ("psv_global_web", "global")] {
            store
                .save_permission(&SavedPermission {
                    id: id.to_string(),
                    project_id: project_id.to_string(),
                    action: if project_id == "global" {
                        "webfetch"
                    } else {
                        "externaldirectory"
                    }
                    .to_string(),
                    resource: if project_id == "global" { "*" } else { DIR }.to_string(),
                    time_created_ms: None,
                })
                .await
                .unwrap();
        }
        let (plane, requests, _owner) = bridge(&store);
        assert_eq!(requests.restore_saved(&plane, false).await.unwrap(), 2);

        let a = SessionId::new();
        let b = SessionId::new();
        let in_a = plane.for_session(a).with_grant_scope(project("prj_a"));
        let in_b = plane.for_session(b).with_grant_scope(project("prj_b"));
        assert!(!ask_and_reply(&requests, &in_a, a, PermissionReply::Once).await);
        assert!(ask_and_reply(&requests, &in_b, b, PermissionReply::Once).await);
        in_b.assert(Action::WebFetch, Resource::Url("https://x".to_string()))
            .await
            .expect("global rows apply to every project");

        assert!(
            ask_and_reply_for(
                &requests,
                &in_a,
                a,
                "/outside/a/nested/*",
                PermissionReply::Once
            )
            .await,
            "a restored `<dir>/*` row grants exactly that directory, not a subdirectory"
        );
        assert!(
            ask_and_reply_for(&requests, &in_a, a, "/outside/*", PermissionReply::Once).await,
            "nor its parent"
        );

        requests.remove_saved("psv_a", &plane).await.unwrap();
        assert!(ask_and_reply(&requests, &in_a, a, PermissionReply::Once).await);
    }
}
