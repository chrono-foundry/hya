//! Workspace filesystem, Git worktree APIs, and configured project reference hooks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use hya_runtime_abi::hya_tool::ProjectScope;
use hya_runtime_abi::{
    ApiMethod, ApiScope, HostError, HostRuntime, NativeApiEndpoint, NativeBundleApiHandler,
    NativeBundleApiReply, NativeBundleApiRequest,
};
use serde_json::{Value, json};

mod files;
mod references;
mod worktrees;

pub(crate) const BUNDLE_ID: &str = "hya/workspace-files";

/// `BundleApi` handler serving `/fs/*` and `/worktrees/*` within allowed workspace roots.
pub struct WorkspaceApi {
    runtime: Arc<dyn HostRuntime>,
    endpoints: Vec<NativeApiEndpoint>,
}

impl WorkspaceApi {
    /// Construct the workspace-files API handler backed by `runtime`.
    #[must_use]
    pub fn new(runtime: Arc<dyn HostRuntime>) -> Self {
        use ApiMethod::{Delete, Get, Post};
        let endpoints = [
            ("read-file", Get, "/fs/read", "Read file bytes."),
            ("list-directory", Get, "/fs/list", "List directory entries."),
            ("find-files", Get, "/fs/find", "Find paths by glob."),
            (
                "search-text",
                Get,
                "/fs/search",
                "Search files for literal text.",
            ),
            ("list-worktrees", Get, "/worktrees", "List Git worktrees."),
            (
                "create-worktree",
                Post,
                "/worktrees",
                "Create a Git worktree.",
            ),
            (
                "delete-worktree",
                Delete,
                "/worktrees/{worktree}",
                "Remove a Git worktree.",
            ),
            (
                "reset-worktree",
                Post,
                "/worktrees/{worktree}/reset",
                "Clean and reset a Git worktree.",
            ),
        ]
        .into_iter()
        .map(|(id, method, path, description)| NativeApiEndpoint {
            id: id.to_owned(),
            method,
            scope: ApiScope::Global,
            path: path.to_owned(),
            description: description.to_owned(),
        })
        .collect();
        Self { runtime, endpoints }
    }

    async fn authorize_directory(&self, requested: Option<&str>) -> Result<PathBuf, HostError> {
        let path = parse_directory(requested)?;
        let roots = self
            .runtime
            .session_store()
            .allowed_workspace_roots()
            .await?;
        let Some(first) = roots.first() else {
            return Err(HostError::PermissionDenied(
                "directory is outside any registered project or active session workspace".into(),
            ));
        };
        let scope = ProjectScope::new(first, &roots);
        if !scope.contains(path) {
            return Err(HostError::PermissionDenied(format!(
                "directory `{}` is outside any registered project or active session workspace",
                path.display()
            )));
        }
        Ok(path.to_path_buf())
    }

    async fn call(&self, request: NativeBundleApiRequest) -> Result<Value, HostError> {
        match request.api.as_str() {
            "read-file" => {
                let root = self
                    .authorize_directory(request.query.get("directory").map(String::as_str))
                    .await?;
                files::read(&root, &request.query).await
            }
            "list-directory" => {
                let root = self
                    .authorize_directory(request.query.get("directory").map(String::as_str))
                    .await?;
                files::list(&root, &request.query).await
            }
            "find-files" => {
                let root = self
                    .authorize_directory(request.query.get("directory").map(String::as_str))
                    .await?;
                files::find(root, &request.query).await
            }
            "search-text" => {
                let root = self
                    .authorize_directory(request.query.get("directory").map(String::as_str))
                    .await?;
                files::search_text(root, &request.query).await
            }
            "list-worktrees" | "create-worktree" | "delete-worktree" | "reset-worktree" => {
                let (body, raw_dir) = worktrees::parse_request(&request)?;
                let source = self.authorize_directory(raw_dir.as_deref()).await?;
                worktrees::call(&request, &source, body).await
            }
            _ => unreachable!("the BundleApi router selects a declared endpoint"),
        }
    }
}

#[async_trait]
impl NativeBundleApiHandler for WorkspaceApi {
    fn id(&self) -> &str {
        "workspace-files"
    }

    fn endpoints(&self) -> &[NativeApiEndpoint] {
        &self.endpoints
    }

    async fn handle(
        &self,
        request: NativeBundleApiRequest,
    ) -> Result<NativeBundleApiReply, HostError> {
        let (status, body) = match self.call(request).await {
            Ok(body) => (200, body),
            Err(error) => {
                let (status, code, message) = match error {
                    HostError::InvalidInput(message) => (400, "invalid_argument", message),
                    HostError::PermissionDenied(message) => (403, "permission_denied", message),
                    HostError::NotFound(message) => (404, "not_found", message),
                    HostError::Internal(message) => (500, "internal", message),
                    other => return Err(other),
                };
                (
                    status,
                    json!({ "error": { "code": code, "message": message } }),
                )
            }
        };
        Ok(NativeBundleApiReply { status, body })
    }
}

fn parse_directory(requested: Option<&str>) -> Result<&Path, HostError> {
    let named = requested.unwrap_or_default().trim();
    if named.is_empty() {
        return Err(HostError::InvalidInput(
            "this endpoint needs a directory scope: set the request's `directory` field (hya serve has no working directory)".into(),
        ));
    }
    let path = Path::new(named);
    if !path.is_absolute() {
        return Err(HostError::InvalidInput(format!(
            "the directory scope must be an absolute path, got `{named}`"
        )));
    }
    Ok(path)
}

hya_runtime_abi::export_native_bundle_v2!(|context, out| {
    let runtime = Arc::clone(context.runtime());
    out.api_handlers
        .push(Arc::new(WorkspaceApi::new(Arc::clone(&runtime))));
    out.hooks
        .push(Arc::new(references::WorkspaceReferencesHook::new(runtime)));
});

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use hya_bundle::{Bundle, PreparedAgent};
    use hya_runtime_abi::hya_proto::{
        ActorClaim, AgentName, Envelope, Event, EventSeq, Message, MessageId, ModelRef, Projection,
        SessionId,
    };
    use hya_runtime_abi::hya_tool::{Action, AgentDef, Decision, Resource, SkillCatalogEntry};
    use hya_runtime_abi::{
        BundleApiInvocation, BundleApiResult, BundleCatalogSummary, BundleClaimLease,
        BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind, HostBundleStorage,
        HostCatalogReader, HostEventBus, HostExtensionRegistry, HostModelCaller, HostSessionStore,
        HostTurnRunner, ModelCallRequest, ModelCallResponse, ModelStreamChunk, ModelWindowInfo,
        NativeChatParamsInput, NativeHook, SessionListFilter, SessionSummaryMeta, TurnOutcome,
        TurnSpawnRequest, TurnStartRequest, TurnStatus,
    };
    use tokio::sync::{broadcast, mpsc};
    use tokio_util::sync::CancellationToken;

    use super::*;

    pub(crate) struct StubHost {
        pub(crate) roots: Vec<PathBuf>,
        pub(crate) bundle_cfg: Mutex<Value>,
        pub(crate) global_cfg: Mutex<Value>,
        pub(crate) session_workdirs: BTreeMap<SessionId, PathBuf>,
    }

    impl StubHost {
        pub(crate) fn with_roots(roots: Vec<PathBuf>) -> Arc<Self> {
            Arc::new(Self {
                roots,
                bundle_cfg: Mutex::new(Value::Null),
                global_cfg: Mutex::new(Value::Null),
                session_workdirs: BTreeMap::new(),
            })
        }
    }

    #[async_trait]
    impl HostSessionStore for StubHost {
        async fn session_exists(&self, _session: SessionId) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn read_events(
            &self,
            _session: SessionId,
            _after_seq: Option<EventSeq>,
            _limit: Option<usize>,
        ) -> Result<Vec<Envelope>, HostError> {
            Ok(Vec::new())
        }
        async fn append_events(
            &self,
            _session: SessionId,
            _claim: Option<ActorClaim>,
            _events: Vec<Event>,
        ) -> Result<Vec<Envelope>, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn append_extension_event(
            &self,
            _session: SessionId,
            _bundle: &str,
            _kind: &str,
            _payload: Value,
            _claim: Option<ActorClaim>,
        ) -> Result<Envelope, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn read_projection(&self, _session: SessionId) -> Result<Arc<Projection>, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn read_extension_state(
            &self,
            _session: SessionId,
            _bundle: &str,
        ) -> Result<Option<Value>, HostError> {
            Ok(None)
        }
        async fn session_metadata(
            &self,
            session: SessionId,
        ) -> Result<Option<SessionSummaryMeta>, HostError> {
            Ok(self
                .session_workdirs
                .get(&session)
                .map(|dir| SessionSummaryMeta {
                    session,
                    parent: None,
                    agent: None,
                    model: None,
                    workdir: Some(dir.to_string_lossy().into_owned()),
                    title: None,
                    project: None,
                    archived: false,
                    metadata: Value::Null,
                    event_count: 1,
                }))
        }
        async fn list_sessions(
            &self,
            _filter: SessionListFilter,
        ) -> Result<Vec<SessionSummaryMeta>, HostError> {
            Ok(Vec::new())
        }
        async fn allowed_workspace_roots(&self) -> Result<Vec<PathBuf>, HostError> {
            Ok(self.roots.clone())
        }
    }

    #[async_trait]
    impl HostBundleStorage for StubHost {
        async fn get_state(
            &self,
            _bundle: &str,
            _scope: &str,
            _key: &str,
        ) -> Result<Option<BundleStateEntry>, HostError> {
            Ok(None)
        }
        async fn put_state(
            &self,
            _bundle: &str,
            _scope: &str,
            _key: &str,
            _value: Value,
            _expected_version: Option<u64>,
        ) -> Result<BundleStateEntry, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn delete_state(
            &self,
            _bundle: &str,
            _scope: &str,
            _key: &str,
        ) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn list_state(
            &self,
            _bundle: &str,
            _scope: &str,
            _prefix: Option<&str>,
        ) -> Result<Vec<BundleStateEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn acquire_claim(
            &self,
            _request: BundleClaimRequest,
        ) -> Result<BundleClaimLease, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn renew_claim(
            &self,
            _lease: &BundleClaimLease,
            _ttl_millis: u64,
        ) -> Result<BundleClaimLease, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn release_claim(&self, _lease: &BundleClaimLease) -> Result<(), HostError> {
            Ok(())
        }
        async fn read_claim(
            &self,
            _bundle: &str,
            _resource_key: &str,
        ) -> Result<Option<BundleClaimLease>, HostError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl HostTurnRunner for StubHost {
        async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn run_turn(
            &self,
            _request: TurnStartRequest,
            _cancel: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn spawn_session_and_run(
            &self,
            _request: TurnSpawnRequest,
            _cancel: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn steer_turn(&self, _session: SessionId, _message: String) -> Result<(), HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn cancel_turn(
            &self,
            _session: SessionId,
            _reason: Option<String>,
        ) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn turn_status(&self, _session: SessionId) -> Result<TurnStatus, HostError> {
            Ok(TurnStatus::Idle)
        }
    }

    #[async_trait]
    impl HostModelCaller for StubHost {
        async fn complete(
            &self,
            _request: ModelCallRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelCallResponse, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn stream(
            &self,
            _request: ModelCallRequest,
            _cancel: CancellationToken,
        ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn compact_window(
            &self,
            _model: &ModelRef,
            _messages: &[Message],
        ) -> Result<Option<String>, HostError> {
            Ok(None)
        }
        async fn model_window(
            &self,
            _model: &ModelRef,
        ) -> Result<Option<ModelWindowInfo>, HostError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl HostEventBus for StubHost {
        fn publish(&self, _envelope: Envelope) -> Result<(), HostError> {
            Ok(())
        }
        fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
            Ok(broadcast::channel(1).1)
        }
        async fn publish_extension(
            &self,
            _session: SessionId,
            _bundle: &str,
            _kind: &str,
            _payload: Value,
        ) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[async_trait]
    impl HostCatalogReader for StubHost {
        async fn list_agents(
            &self,
            _session: Option<SessionId>,
        ) -> Result<Vec<AgentDef>, HostError> {
            Ok(Vec::new())
        }
        async fn get_agent(
            &self,
            _name: &AgentName,
            _session: Option<SessionId>,
        ) -> Result<Option<PreparedAgent>, HostError> {
            Ok(None)
        }
        async fn list_skills(
            &self,
            _session: Option<SessionId>,
        ) -> Result<Vec<SkillCatalogEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
            Ok(Vec::new())
        }
        async fn get_bundle(&self, _id: &str) -> Result<Option<Bundle>, HostError> {
            Ok(None)
        }
        async fn bundle_config(&self, _bundle_id: &str) -> Result<Value, HostError> {
            Ok(self.bundle_cfg.lock().unwrap().clone())
        }
        async fn global_config(&self) -> Result<Value, HostError> {
            Ok(self.global_cfg.lock().unwrap().clone())
        }
    }

    #[async_trait]
    impl HostExtensionRegistry for StubHost {
        async fn list_extensions(
            &self,
            _kind: Option<ExtensionKind>,
        ) -> Result<Vec<ExtensionEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn has_bundle(&self, _bundle_id: &str) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn invoke_bundle_api(
            &self,
            _call: BundleApiInvocation,
        ) -> Result<BundleApiResult, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn invoke_tool(
            &self,
            _session: Option<SessionId>,
            _tool_name: &str,
            _input: Value,
            _cancel: CancellationToken,
        ) -> Result<Value, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
    }

    impl HostRuntime for StubHost {
        fn session_store(&self) -> &dyn HostSessionStore {
            self
        }
        fn bundle_storage(&self) -> &dyn HostBundleStorage {
            self
        }
        fn turn_runner(&self) -> &dyn HostTurnRunner {
            self
        }
        fn model_caller(&self) -> &dyn HostModelCaller {
            self
        }
        fn event_bus(&self) -> &dyn HostEventBus {
            self
        }
        fn catalog_reader(&self) -> &dyn HostCatalogReader {
            self
        }
        fn extension_registry(&self) -> &dyn HostExtensionRegistry {
            self
        }
    }

    fn req(
        api: &str,
        method: ApiMethod,
        path: &str,
        query: &[(&str, &str)],
    ) -> NativeBundleApiRequest {
        NativeBundleApiRequest {
            api: api.to_string(),
            method,
            scope: ApiScope::Global,
            path: path.to_string(),
            path_params: BTreeMap::new(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            body: Value::Null,
            session: None,
        }
    }

    #[tokio::test]
    async fn api_enforces_project_scope_containment_and_rejects_symlink_escape() {
        let scratch = tempfile::tempdir().unwrap();
        let allowed = scratch.path().join("project");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(allowed.join("ok.txt"), "hello").unwrap();
        std::fs::write(outside.join("secret.txt"), "topsecret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, allowed.join("escape-dir")).unwrap();

        let api = WorkspaceApi::new(StubHost::with_roots(vec![allowed.clone()]));

        // Outside root (/etc and sibling outside dir) rejected with 403.
        for bad in ["/etc", outside.to_str().unwrap()] {
            let reply = api
                .handle(req(
                    "list-directory",
                    ApiMethod::Get,
                    "/fs/list",
                    &[("directory", bad)],
                ))
                .await
                .unwrap();
            assert_eq!(reply.status, 403, "{bad}: {reply:?}");
            assert_eq!(reply.body["error"]["code"], "permission_denied");
        }

        // Symlink inside project pointing outside rejected with 403.
        #[cfg(unix)]
        {
            let reply = api
                .handle(req(
                    "read-file",
                    ApiMethod::Get,
                    "/fs/read",
                    &[
                        ("directory", allowed.join("escape-dir").to_str().unwrap()),
                        ("path", "secret.txt"),
                    ],
                ))
                .await
                .unwrap();
            assert_eq!(reply.status, 403, "{reply:?}");
            assert_eq!(reply.body["error"]["code"], "permission_denied");
        }

        // Empty allowed roots fails closed.
        let closed_api = WorkspaceApi::new(StubHost::with_roots(Vec::new()));
        let reply = closed_api
            .handle(req(
                "list-directory",
                ApiMethod::Get,
                "/fs/list",
                &[("directory", allowed.to_str().unwrap())],
            ))
            .await
            .unwrap();
        assert_eq!(reply.status, 403);

        // Allowed root succeeds.
        let ok = api
            .handle(req(
                "read-file",
                ApiMethod::Get,
                "/fs/read",
                &[("directory", allowed.to_str().unwrap()), ("path", "ok.txt")],
            ))
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
    }

    #[tokio::test]
    async fn references_hook_injects_xml_prompt_and_authorizes_external_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let workspace = scratch.path().join("workspace");
        let ref_dir = scratch.path().join("docs-ref");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&ref_dir).unwrap();
        let session = SessionId::new();
        let mut session_workdirs = BTreeMap::new();
        session_workdirs.insert(session, workspace.clone());
        let host = Arc::new(StubHost {
            roots: vec![workspace.clone()],
            bundle_cfg: Mutex::new(json!({
                "references": {
                    "docs": {
                        "path": ref_dir.to_string_lossy(),
                        "description": "Shared API documentation"
                    }
                }
            })),
            global_cfg: Mutex::new(Value::Null),
            session_workdirs,
        });
        let hook = references::WorkspaceReferencesHook::new(host);

        let updated = hook
            .chat_params(NativeChatParamsInput {
                session,
                root_session: session,
                agent: None,
                message: MessageId::new(),
                params: json!({ "system": "Base prompt." }),
            })
            .await
            .unwrap();
        let system = updated["system"].as_str().unwrap();
        assert!(system.starts_with("Base prompt.\n\n"));
        assert!(system.contains("<available_references>"));
        assert!(system.contains("<name>docs</name>"));
        assert!(system.contains("<description>Shared API documentation</description>"));
        assert!(system.contains("</available_references>"));

        let canonical_ref = std::fs::canonicalize(&ref_dir).unwrap();
        let allow = hook
            .permission_ask(
                Some(session),
                Action::ExternalDirectory,
                &Resource::Path(format!("{}/*", canonical_ref.to_string_lossy())),
            )
            .await
            .unwrap();
        assert!(matches!(allow, Some(Decision::AllowOnce)));

        let defer = hook
            .permission_ask(
                Some(session),
                Action::ExternalDirectory,
                &Resource::Path("/etc/*".to_string()),
            )
            .await
            .unwrap();
        assert!(defer.is_none());
    }
}

mod git;
