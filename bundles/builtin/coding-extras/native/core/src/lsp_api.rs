//! [`NativeBundleApiHandler`] for `hya/coding-extras`: workspace symbol search
//! through the bundle's configured language servers.
//!
//! `GET /v2/bundles/hya%2Fcoding-extras/api/lsp/symbols?directory=<abs>&query=<q>&limit=<n>`
//! answers `{"symbols": [{"path", "name", "kind", "lineNumber"}]}`.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use hya_runtime_abi::{
    ApiMethod, ApiScope, HostError, HostRuntime, NativeApiEndpoint, NativeBundleApiHandler,
    NativeBundleApiReply, NativeBundleApiRequest,
};
use hya_tool::path::display_path;
use hya_tool::{Action, ProjectScope, Resource};
use serde_json::{Value, json};

use crate::lsp_service::uri_to_file_path;
use crate::service::{BUNDLE_ID, CodingExtrasState};

/// Symbols returned when the request sets no `limit` (or `0`).
const DEFAULT_LIMIT: usize = 10;
/// Largest accepted `limit`.
const MAX_LIMIT: usize = 100;

static ENDPOINTS: LazyLock<[NativeApiEndpoint; 1]> = LazyLock::new(|| {
    [NativeApiEndpoint {
        id: "search_symbols".to_owned(),
        method: ApiMethod::Get,
        scope: ApiScope::Global,
        path: "/lsp/symbols".to_owned(),
        description: "Search workspace symbols under a directory through the configured \
                      language servers."
            .to_owned(),
    }]
});

/// `BundleApi` handler serving `GET /lsp/symbols` from the bundle's LSP state.
pub struct LspApi {
    state: Arc<CodingExtrasState>,
    runtime: Option<Arc<dyn HostRuntime>>,
}

impl LspApi {
    /// Serve symbol search from `state`'s language servers without a host runtime
    /// (fails closed on directory containment).
    #[must_use]
    pub fn new(state: Arc<CodingExtrasState>) -> Self {
        Self {
            state,
            runtime: None,
        }
    }

    /// Serve symbol search from `state`'s language servers with `runtime`
    /// enforcing [`ProjectScope`] containment and [`Action::LanguageServer`]
    /// permissions.
    #[must_use]
    pub fn with_runtime(state: Arc<CodingExtrasState>, runtime: Arc<dyn HostRuntime>) -> Self {
        Self {
            state,
            runtime: Some(runtime),
        }
    }
}

#[async_trait]
impl NativeBundleApiHandler for LspApi {
    fn id(&self) -> &str {
        BUNDLE_ID
    }

    fn endpoints(&self) -> &[NativeApiEndpoint] {
        ENDPOINTS.as_slice()
    }

    async fn handle(
        &self,
        request: NativeBundleApiRequest,
    ) -> Result<NativeBundleApiReply, HostError> {
        let directory = request
            .query
            .get("directory")
            .map(|value| value.trim())
            .unwrap_or_default();
        if !Path::new(directory).is_absolute() {
            return Ok(invalid_argument(format!(
                "directory must be an absolute path, got `{directory}`"
            )));
        }
        let limit = match request.query.get("limit").map(|raw| raw.parse::<usize>()) {
            None | Some(Ok(0)) => DEFAULT_LIMIT,
            Some(Ok(limit)) => limit.min(MAX_LIMIT),
            Some(Err(error)) => return Ok(invalid_argument(format!("invalid limit: {error}"))),
        };
        let query = request.query.get("query").cloned().unwrap_or_default();
        let root = Path::new(directory);

        // Enforce ProjectScope containment before touching the filesystem or LSP.
        let Some(runtime) = self.runtime.as_ref() else {
            return Ok(permission_denied(
                "directory is outside any registered project or active session workspace".into(),
            ));
        };
        let roots = runtime.session_store().allowed_workspace_roots().await?;
        let Some(first) = roots.first() else {
            return Ok(permission_denied(
                "directory is outside any registered project or active session workspace".into(),
            ));
        };
        let scope = ProjectScope::new(first, &roots);
        if !scope.contains(root) {
            return Ok(permission_denied(format!(
                "directory `{directory}` is outside any registered project or active session workspace"
            )));
        }

        // Reject regular files or missing paths so ProcessLspProvider never calls didOpen.
        let canonical_root = match tokio::fs::canonicalize(root).await {
            Ok(canonical) if canonical.is_dir() => canonical,
            Ok(_) => {
                return Ok(invalid_argument(format!(
                    "directory must refer to an existing directory, got `{directory}`"
                )));
            }
            Err(_) => {
                return Ok(invalid_argument(format!(
                    "directory does not exist: `{directory}`"
                )));
            }
        };
        if !scope.contains(&canonical_root) {
            return Ok(permission_denied(format!(
                "directory `{directory}` escapes registered project or active session workspace"
            )));
        }

        // Enforce Action::LanguageServer permission policy.
        if let Err(error) = runtime
            .catalog_reader()
            .authorize_permission(
                Action::LanguageServer,
                Resource::Path(display_path(&canonical_root)),
                Some("lsp"),
                true,
            )
            .await
        {
            return match error {
                HostError::PermissionDenied(message) => Ok(permission_denied(message)),
                other => Err(other),
            };
        }

        let rows = match self
            .state
            .lsp()
            .workspace_symbols(&canonical_root, query)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                return Ok(NativeBundleApiReply {
                    status: 502,
                    body: json!({ "error": { "code": "lsp_failed", "message": error.to_string() } }),
                });
            }
        };
        let symbols: Vec<Value> = rows
            .iter()
            .take(limit)
            .map(|row| symbol(&canonical_root, row))
            .collect();
        Ok(NativeBundleApiReply {
            status: 200,
            body: json!({ "symbols": symbols }),
        })
    }
}

fn invalid_argument(message: String) -> NativeBundleApiReply {
    NativeBundleApiReply {
        status: 400,
        body: json!({ "error": { "code": "invalid_argument", "message": message } }),
    }
}

fn permission_denied(message: String) -> NativeBundleApiReply {
    NativeBundleApiReply {
        status: 403,
        body: json!({ "error": { "code": "permission_denied", "message": message } }),
    }
}

/// One LSP `SymbolInformation`/`WorkspaceSymbol` row in the response shape:
/// `path` relative to `root`, 1-based `lineNumber` (0 when the server sent no
/// range).
fn symbol(root: &Path, row: &Value) -> Value {
    let location = row.get("location");
    let path = location
        .and_then(|location| location.get("uri"))
        .and_then(Value::as_str)
        .and_then(uri_to_file_path)
        .map(|file| display_path(file.strip_prefix(root).unwrap_or(&file)))
        .unwrap_or_default();
    let line_number = location
        .and_then(|location| location.pointer("/range/start/line"))
        .and_then(Value::as_u64)
        .map_or(0, |line| line + 1);
    json!({
        "path": path,
        "name": row.get("name").and_then(Value::as_str).unwrap_or_default(),
        "kind": symbol_kind(row.get("kind").and_then(Value::as_u64)),
        "lineNumber": line_number,
    })
}

/// Collapse an LSP `SymbolKind` number into the four response kinds.
fn symbol_kind(kind: Option<u64>) -> &'static str {
    match kind {
        // Method, Constructor, Function.
        Some(6 | 9 | 12) => "SYMBOL_KIND_FUNCTION",
        // Class, Enum, Interface, Struct, TypeParameter.
        Some(5 | 10 | 11 | 23 | 26) => "SYMBOL_KIND_TYPE",
        // Module, Namespace, Package.
        Some(2..=4) => "SYMBOL_KIND_MODULE",
        _ => "SYMBOL_KIND_OTHER",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use hya_bundle::{Bundle, PreparedAgent};
    use hya_proto::{
        ActorClaim, AgentName, Envelope, Event, EventSeq, Message, ModelRef, Projection, SessionId,
    };
    use hya_runtime_abi::{
        BundleApiInvocation, BundleApiResult, BundleCatalogSummary, BundleClaimLease,
        BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind, HostBundleStorage,
        HostCatalogReader, HostEventBus, HostExtensionRegistry, HostModelCaller, HostSessionStore,
        HostTurnRunner, ModelCallRequest, ModelCallResponse, ModelStreamChunk, ModelWindowInfo,
        SessionListFilter, SessionSummaryMeta, TurnOutcome, TurnSpawnRequest, TurnStartRequest,
        TurnStatus,
    };
    use hya_tool::{AgentDef, SkillCatalogEntry};
    use tokio::sync::{broadcast, mpsc};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::formatter::FormatterPlane;
    use crate::lsp_service::{LspError, LspOperation, LspPlane, LspProvider, LspRequest};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("hya-lsp-api-{label}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(std::fs::canonicalize(path).unwrap())
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct LspTestHost {
        roots: Vec<PathBuf>,
        deny_lsp: bool,
    }

    #[async_trait]
    impl HostSessionStore for LspTestHost {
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
            _session: SessionId,
        ) -> Result<Option<SessionSummaryMeta>, HostError> {
            Ok(None)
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
    impl HostBundleStorage for LspTestHost {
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
    impl HostTurnRunner for LspTestHost {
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
    impl HostModelCaller for LspTestHost {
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
    impl HostEventBus for LspTestHost {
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
    impl HostCatalogReader for LspTestHost {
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
            Ok(Value::Null)
        }
        async fn global_config(&self) -> Result<Value, HostError> {
            Ok(Value::Null)
        }
        async fn authorize_permission(
            &self,
            action: Action,
            _resource: Resource,
            _tool: Option<&str>,
            _read_only: bool,
        ) -> Result<(), HostError> {
            if self.deny_lsp && action == Action::LanguageServer {
                return Err(HostError::PermissionDenied("lsp denied by policy".into()));
            }
            Ok(())
        }
    }

    #[async_trait]
    impl HostExtensionRegistry for LspTestHost {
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

    impl HostRuntime for LspTestHost {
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

    struct SymbolLsp {
        rows: Vec<Value>,
        requests: Arc<Mutex<Vec<LspRequest>>>,
    }

    #[async_trait]
    impl LspProvider for SymbolLsp {
        async fn has_clients(&self, _file: &Path) -> Result<bool, LspError> {
            Ok(true)
        }

        async fn execute(&self, request: LspRequest) -> Result<Vec<Value>, LspError> {
            self.requests.lock().unwrap().push(request);
            Ok(self.rows.clone())
        }
    }

    fn get(query: &[(&str, &str)]) -> NativeBundleApiRequest {
        NativeBundleApiRequest {
            api: "search_symbols".into(),
            method: ApiMethod::Get,
            scope: ApiScope::Global,
            path: "/lsp/symbols".into(),
            path_params: BTreeMap::new(),
            query: query
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            body: Value::Null,
            session: None,
        }
    }

    #[tokio::test]
    async fn search_symbols_maps_lsp_rows_under_the_directory() {
        let dir = TempDir::new("ok");
        let work = dir.0.to_string_lossy().into_owned();
        let file_uri = format!("file://{work}/src/main.ts");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let row = |name: &str, kind: u64, line: u64| {
            json!({
                "name": name,
                "kind": kind,
                "location": {
                    "uri": file_uri,
                    "range": { "start": { "line": line, "character": 0 } }
                }
            })
        };
        let host: Arc<dyn HostRuntime> = Arc::new(LspTestHost {
            roots: vec![dir.0.clone()],
            deny_lsp: false,
        });
        let api = LspApi::with_runtime(
            Arc::new(CodingExtrasState::with_planes(
                FormatterPlane::default(),
                LspPlane::new(Arc::new(SymbolLsp {
                    rows: vec![row("qaSymbol", 12, 4), row("Shape", 5, 9)],
                    requests: Arc::clone(&requests),
                })),
            )),
            host,
        );
        assert_eq!(api.endpoints()[0].path, "/lsp/symbols");

        let reply = api
            .handle(get(&[("directory", &work), ("query", "qa")]))
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(
            reply.body,
            json!({ "symbols": [
                { "path": "src/main.ts", "name": "qaSymbol", "kind": "SYMBOL_KIND_FUNCTION", "lineNumber": 5 },
                { "path": "src/main.ts", "name": "Shape", "kind": "SYMBOL_KIND_TYPE", "lineNumber": 10 },
            ]})
        );
        {
            let calls = requests.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].operation, LspOperation::WorkspaceSymbol);
            assert_eq!(calls[0].file, dir.0);
            assert_eq!(calls[0].query.as_deref(), Some("qa"));
        }

        let limited = api
            .handle(get(&[("directory", &work), ("limit", "1")]))
            .await
            .unwrap();
        assert_eq!(limited.body["symbols"].as_array().unwrap().len(), 1);

        for bad in [
            get(&[("query", "qa")]),
            get(&[("directory", "work")]),
            get(&[("directory", &work), ("limit", "many")]),
        ] {
            let reply = api.handle(bad).await.unwrap();
            assert_eq!(reply.status, 400);
            assert_eq!(reply.body["error"]["code"], "invalid_argument");
        }
    }

    #[tokio::test]
    async fn search_symbols_rejects_outside_dirs_symlinks_regular_files_and_denied_permission() {
        let dir = TempDir::new("guard");
        let outside = TempDir::new("outside");
        let secret_file = dir.0.join("secret.rs");
        std::fs::write(&secret_file, "fn secret() {}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside.0, dir.0.join("escape")).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let make_api = |deny_lsp: bool| {
            let host: Arc<dyn HostRuntime> = Arc::new(LspTestHost {
                roots: vec![dir.0.clone()],
                deny_lsp,
            });
            LspApi::with_runtime(
                Arc::new(CodingExtrasState::with_planes(
                    FormatterPlane::default(),
                    LspPlane::new(Arc::new(SymbolLsp {
                        rows: Vec::new(),
                        requests: Arc::clone(&requests),
                    })),
                )),
                host,
            )
        };

        let api = make_api(false);

        // /etc and sibling outside directory rejected with 403.
        for bad in ["/etc", outside.0.to_str().unwrap()] {
            let reply = api.handle(get(&[("directory", bad)])).await.unwrap();
            assert_eq!(reply.status, 403, "{bad}: {reply:?}");
            assert_eq!(reply.body["error"]["code"], "permission_denied");
        }

        // Symlink inside workspace pointing outside rejected with 403.
        #[cfg(unix)]
        {
            let reply = api
                .handle(get(&[(
                    "directory",
                    dir.0.join("escape").to_str().unwrap(),
                )]))
                .await
                .unwrap();
            assert_eq!(reply.status, 403, "{reply:?}");
            assert_eq!(reply.body["error"]["code"], "permission_denied");
        }

        // Passing a regular file to `directory` is rejected with 400 and NEVER invokes LSP.
        let file_reply = api
            .handle(get(&[("directory", secret_file.to_str().unwrap())]))
            .await
            .unwrap();
        assert_eq!(file_reply.status, 400);
        assert_eq!(file_reply.body["error"]["code"], "invalid_argument");

        // Action::LanguageServer denial rejected with 403 and NEVER invokes LSP.
        let denied_api = make_api(true);
        let denied_reply = denied_api
            .handle(get(&[("directory", dir.0.to_str().unwrap())]))
            .await
            .unwrap();
        assert_eq!(denied_reply.status, 403);
        assert_eq!(denied_reply.body["error"]["code"], "permission_denied");

        assert!(
            requests.lock().unwrap().is_empty(),
            "rejected calls must never reach LspProvider::execute / didOpen"
        );
    }

    #[tokio::test]
    async fn search_symbols_without_a_language_server_is_empty() {
        let dir = TempDir::new("empty");
        let host: Arc<dyn HostRuntime> = Arc::new(LspTestHost {
            roots: vec![dir.0.clone()],
            deny_lsp: false,
        });
        let api = LspApi::with_runtime(Arc::new(CodingExtrasState::new()), host);
        let reply = api
            .handle(get(&[("directory", dir.0.to_str().unwrap())]))
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, json!({ "symbols": [] }));
    }
}
