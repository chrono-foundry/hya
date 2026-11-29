//! Read-only activity query for sessions sharing a Project.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use hya_proto::{SessionId, ToolSchema, now_millis};
use hya_runtime_abi::{HostError, HostRuntime, HostSessionStore, SessionSummaryMeta, TurnStatus};
use hya_tool::tool::obj_schema;
use hya_tool::{Tool, ToolCtx, ToolError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How far back the query looks without `since_ms`.
const DEFAULT_WINDOW_MS: i64 = 2 * 60 * 60 * 1000;
/// Parent links followed to find a session's lineage root.
const MAX_LINEAGE_DEPTH: usize = 64;

/// Read-only activity query tool for sessions sharing a Project.
pub(crate) struct ProjectActivityTool {
    host: Arc<dyn HostRuntime>,
}

impl ProjectActivityTool {
    pub(crate) fn new(host: Arc<dyn HostRuntime>) -> Self {
        Self { host }
    }
}

#[derive(Deserialize, Default)]
struct Input {
    since_ms: Option<i64>,
    limit: Option<usize>,
    #[serde(default)]
    include_self: bool,
}

#[derive(Serialize)]
struct ActivitySession {
    id: String,
    agent: String,
    title: String,
    status: &'static str,
    last_activity_ms: i64,
    workdir: String,
    parent: Option<String>,
    lineage_root: String,
    relation: &'static str,
}

#[derive(Serialize)]
struct ActivityFile {
    path: String,
    session: String,
    last_changed_ms: i64,
    change_kind: &'static str,
}

#[async_trait]
impl Tool for ProjectActivityTool {
    fn name(&self) -> &str {
        "project_activity"
    }

    fn schema(&self) -> ToolSchema {
        obj_schema(
            "project_activity",
            "Show recent sessions and changed files in the caller's Project. Busy/idle is daemon-local live state.",
            json!({
                "since_ms": {"type":"integer", "description":"Unix epoch milliseconds; defaults to the last two hours"},
                "limit": {"type":"integer", "minimum":1, "maximum":200, "default":50},
                "include_self": {"type":"boolean", "default":false}
            }),
            &[],
        )
    }

    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        let input: Input =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let caller = ctx
            .session
            .ok_or_else(|| ToolError::Other("project activity needs a session".into()))?;
        activity(self.host.as_ref(), caller, input)
            .await
            .map_err(|error| ToolError::Other(error.to_string()))
    }
}

async fn activity(
    host: &dyn HostRuntime,
    caller: SessionId,
    input: Input,
) -> Result<Value, HostError> {
    let store = host.session_store();
    let caller_meta = store.session_metadata(caller).await?;
    let caller_parent = caller_meta.as_ref().and_then(|meta| meta.parent);
    let Some(project) = caller_meta.as_ref().and_then(|meta| meta.project) else {
        return Ok(output(
            &[],
            &[],
            "This session has no Project; activity is empty.",
        ));
    };
    let mut meta_cache: HashMap<SessionId, Option<SessionSummaryMeta>> = HashMap::new();
    meta_cache.insert(caller, caller_meta);
    let mut root_cache: HashMap<SessionId, SessionId> = HashMap::new();

    let since = input
        .since_ms
        .unwrap_or_else(|| now_millis().saturating_sub(DEFAULT_WINDOW_MS));
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let exclude = (!input.include_self).then_some(caller);
    let changes = store
        .project_changes(project, since, limit, exclude)
        .await?;
    let mut sessions = Vec::with_capacity(changes.sessions.len());
    for row in changes.sessions {
        let meta = cached_meta(store, row.session, &mut meta_cache).await?;
        let parent = meta.as_ref().and_then(|meta| meta.parent);
        let agent = meta
            .as_ref()
            .and_then(|meta| meta.agent.as_ref())
            .map_or_else(|| "unknown".to_string(), ToString::to_string);
        let title = meta
            .as_ref()
            .and_then(|meta| meta.title.clone())
            .unwrap_or_default();
        let workdir = meta
            .as_ref()
            .and_then(|meta| meta.workdir.clone())
            .unwrap_or_default();
        let relation = if row.session == caller {
            "self"
        } else if caller_parent == Some(row.session) {
            "parent"
        } else if parent == Some(caller) {
            "child"
        } else if parent.is_some() && parent == caller_parent {
            "sibling"
        } else {
            "unrelated"
        };
        let busy = host.turn_runner().turn_status(row.session).await? == TurnStatus::Running;
        let root = lineage_root(store, row.session, parent, &mut meta_cache, &mut root_cache)
            .await?
            .to_string();
        sessions.push(ActivitySession {
            id: row.session.to_string(),
            agent,
            title,
            status: if busy { "busy" } else { "idle" },
            last_activity_ms: row.updated_ms,
            workdir,
            parent: parent.map(|parent| parent.to_string()),
            lineage_root: root,
            relation,
        });
    }
    let files: Vec<ActivityFile> = changes
        .files
        .into_iter()
        .map(|file| ActivityFile {
            path: file.path,
            session: file.session.to_string(),
            last_changed_ms: file.changed_ms,
            change_kind: if file.created { "created" } else { "changed" },
        })
        .collect();
    Ok(output(
        &sessions,
        &files,
        "busy/idle reflects this daemon's live turn state.",
    ))
}

async fn cached_meta<'a>(
    store: &dyn HostSessionStore,
    session: SessionId,
    cache: &'a mut HashMap<SessionId, Option<SessionSummaryMeta>>,
) -> Result<&'a Option<SessionSummaryMeta>, HostError> {
    if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(session) {
        let loaded = store.session_metadata(session).await?;
        entry.insert(loaded);
    }
    Ok(cache.get(&session).unwrap_or(&None))
}

fn output(sessions: &[ActivitySession], files: &[ActivityFile], note: &str) -> Value {
    json!({
        "title": "Project activity",
        "sessions": sessions,
        "files": files,
        "note": note,
    })
}

/// The session `MAX_LINEAGE_DEPTH` parent links up from `session` at most,
/// stopping at the first one without a parent, memoizing visited sessions so
/// shared ancestors are read at most once.
async fn lineage_root(
    store: &dyn HostSessionStore,
    session: SessionId,
    initial_parent: Option<SessionId>,
    meta_cache: &mut HashMap<SessionId, Option<SessionSummaryMeta>>,
    root_cache: &mut HashMap<SessionId, SessionId>,
) -> Result<SessionId, HostError> {
    if let Some(&root) = root_cache.get(&session) {
        return Ok(root);
    }
    let mut current = session;
    let mut parent = initial_parent;
    let mut visited_order = vec![current];
    let mut seen = HashSet::from([current]);
    let mut resolved_exact = false;

    for _ in 0..MAX_LINEAGE_DEPTH {
        let Some(next) = parent else {
            resolved_exact = true;
            break;
        };
        if let Some(&known_root) = root_cache.get(&next) {
            current = known_root;
            resolved_exact = true;
            break;
        }
        if !seen.insert(next) {
            break;
        }
        current = next;
        visited_order.push(current);
        parent = cached_meta(store, current, meta_cache)
            .await?
            .as_ref()
            .and_then(|meta| meta.parent);
    }

    if resolved_exact {
        for node in visited_order {
            root_cache.insert(node, current);
        }
    }
    Ok(current)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hya_bundle::{Bundle, PreparedAgent};
    use hya_proto::{
        ActorClaim, AgentName, Envelope, Event, EventSeq, Message, ModelRef, ProjectChanges,
        ProjectId, ProjectSessionChange, Projection,
    };
    use hya_runtime_abi::{
        BundleApiInvocation, BundleApiResult, BundleCatalogSummary, BundleClaimLease,
        BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind, HostBundleStorage,
        HostCatalogReader, HostEventBus, HostExtensionRegistry, HostModelCaller, HostTurnRunner,
        ModelCallRequest, ModelCallResponse, ModelStreamChunk, ModelWindowInfo, SessionListFilter,
        TurnOutcome, TurnSpawnRequest, TurnStartRequest,
    };
    use hya_tool::{AgentDef, SkillCatalogEntry};
    use tokio::sync::{broadcast, mpsc};
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct CountingHost {
        sessions: BTreeMap<SessionId, SessionSummaryMeta>,
        changes: ProjectChanges,
        metadata_calls: AtomicUsize,
    }

    #[async_trait]
    impl HostSessionStore for CountingHost {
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
            self.metadata_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.sessions.get(&session).cloned())
        }
        async fn list_sessions(
            &self,
            _filter: SessionListFilter,
        ) -> Result<Vec<SessionSummaryMeta>, HostError> {
            Ok(Vec::new())
        }
        async fn project_changes(
            &self,
            _project: ProjectId,
            _since_ms: i64,
            _limit: usize,
            _exclude: Option<SessionId>,
        ) -> Result<ProjectChanges, HostError> {
            Ok(self.changes.clone())
        }
    }

    #[async_trait]
    impl HostBundleStorage for CountingHost {
        async fn get_state(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<BundleStateEntry>, HostError> {
            Ok(None)
        }
        async fn put_state(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Value,
            _: Option<u64>,
        ) -> Result<BundleStateEntry, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn delete_state(&self, _: &str, _: &str, _: &str) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn list_state(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<BundleStateEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn acquire_claim(
            &self,
            _: BundleClaimRequest,
        ) -> Result<BundleClaimLease, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn renew_claim(
            &self,
            _: &BundleClaimLease,
            _: u64,
        ) -> Result<BundleClaimLease, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn release_claim(&self, _: &BundleClaimLease) -> Result<(), HostError> {
            Ok(())
        }
        async fn read_claim(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<BundleClaimLease>, HostError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl HostTurnRunner for CountingHost {
        async fn spawn_session(&self, _: TurnSpawnRequest) -> Result<SessionId, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn run_turn(
            &self,
            _: TurnStartRequest,
            _: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn spawn_session_and_run(
            &self,
            _: TurnSpawnRequest,
            _: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn steer_turn(&self, _: SessionId, _: String) -> Result<(), HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn cancel_turn(&self, _: SessionId, _: Option<String>) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn turn_status(&self, _: SessionId) -> Result<TurnStatus, HostError> {
            Ok(TurnStatus::Idle)
        }
    }

    #[async_trait]
    impl HostModelCaller for CountingHost {
        async fn complete(
            &self,
            _: ModelCallRequest,
            _: CancellationToken,
        ) -> Result<ModelCallResponse, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn stream(
            &self,
            _: ModelCallRequest,
            _: CancellationToken,
        ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn compact_window(
            &self,
            _: &ModelRef,
            _: &[Message],
        ) -> Result<Option<String>, HostError> {
            Ok(None)
        }
        async fn model_window(&self, _: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl HostEventBus for CountingHost {
        fn publish(&self, _: Envelope) -> Result<(), HostError> {
            Ok(())
        }
        fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
            Ok(broadcast::channel(1).1)
        }
        async fn publish_extension(
            &self,
            _: SessionId,
            _: &str,
            _: &str,
            _: Value,
        ) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[async_trait]
    impl HostCatalogReader for CountingHost {
        async fn list_agents(&self, _: Option<SessionId>) -> Result<Vec<AgentDef>, HostError> {
            Ok(Vec::new())
        }
        async fn get_agent(
            &self,
            _: &AgentName,
            _: Option<SessionId>,
        ) -> Result<Option<PreparedAgent>, HostError> {
            Ok(None)
        }
        async fn list_skills(
            &self,
            _: Option<SessionId>,
        ) -> Result<Vec<SkillCatalogEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
            Ok(Vec::new())
        }
        async fn get_bundle(&self, _: &str) -> Result<Option<Bundle>, HostError> {
            Ok(None)
        }
        async fn bundle_config(&self, _: &str) -> Result<Value, HostError> {
            Ok(Value::Null)
        }
        async fn global_config(&self) -> Result<Value, HostError> {
            Ok(Value::Null)
        }
    }

    #[async_trait]
    impl HostExtensionRegistry for CountingHost {
        async fn list_extensions(
            &self,
            _: Option<ExtensionKind>,
        ) -> Result<Vec<ExtensionEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn has_bundle(&self, _: &str) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn invoke_bundle_api(
            &self,
            _: BundleApiInvocation,
        ) -> Result<BundleApiResult, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn invoke_tool(
            &self,
            _: Option<SessionId>,
            _: &str,
            _: Value,
            _: CancellationToken,
        ) -> Result<Value, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
    }

    impl HostRuntime for CountingHost {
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

    #[tokio::test]
    async fn activity_memoizes_session_metadata_and_lineage_roots() {
        let project = ProjectId::new();
        let root = SessionId::new();
        let mid = SessionId::new();
        let leaves: Vec<SessionId> = (0..5).map(|_| SessionId::new()).collect();
        let make = |session: SessionId, parent: Option<SessionId>| SessionSummaryMeta {
            session,
            parent,
            agent: Some(AgentName::new("build")),
            model: None,
            workdir: Some("/work".into()),
            title: None,
            project: Some(project),
            archived: false,
            metadata: Value::Null,
            event_count: 1,
        };
        let mut sessions = BTreeMap::new();
        sessions.insert(root, make(root, None));
        sessions.insert(mid, make(mid, Some(root)));
        for &leaf in &leaves {
            sessions.insert(leaf, make(leaf, Some(mid)));
        }
        let changes = ProjectChanges {
            sessions: leaves
                .iter()
                .map(|&session| ProjectSessionChange {
                    session,
                    updated_ms: 1000,
                })
                .collect(),
            files: Vec::new(),
        };
        let host = CountingHost {
            sessions,
            changes,
            metadata_calls: AtomicUsize::new(0),
        };

        let result = activity(
            &host,
            leaves[0],
            Input {
                since_ms: Some(0),
                limit: Some(50),
                include_self: true,
            },
        )
        .await
        .unwrap();

        let rows = result["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        for row in rows {
            assert_eq!(row["lineage_root"], root.to_string());
        }
        // Exactly 7 unique sessions (root + mid + 5 leaves) => at most 7 metadata reads total,
        // NOT 1 (caller) + 5 (rows) + 5*2 (unmemoized parent walks) = 16!
        assert_eq!(host.metadata_calls.load(Ordering::Relaxed), 7);
    }
}
