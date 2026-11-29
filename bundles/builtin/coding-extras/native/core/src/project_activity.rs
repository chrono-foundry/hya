//! Read-only activity query for sessions sharing a Project.
use std::sync::Arc;

use async_trait::async_trait;
use hya_proto::{SessionId, ToolSchema, now_millis};
use hya_runtime_abi::{HostError, HostRuntime, TurnStatus};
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
    let Some(project) = caller_meta.and_then(|meta| meta.project) else {
        return Ok(output(
            &[],
            &[],
            "This session has no Project; activity is empty.",
        ));
    };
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
        let meta = store.session_metadata(row.session).await?;
        let parent = meta.as_ref().and_then(|meta| meta.parent);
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
        let meta = meta.as_ref();
        sessions.push(ActivitySession {
            id: row.session.to_string(),
            agent: meta
                .and_then(|meta| meta.agent.as_ref())
                .map_or_else(|| "unknown".to_string(), ToString::to_string),
            title: meta.and_then(|meta| meta.title.clone()).unwrap_or_default(),
            status: if busy { "busy" } else { "idle" },
            last_activity_ms: row.updated_ms,
            workdir: meta
                .and_then(|meta| meta.workdir.clone())
                .unwrap_or_default(),
            parent: parent.map(|parent| parent.to_string()),
            lineage_root: lineage_root(host, row.session, parent).await?.to_string(),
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

fn output(sessions: &[ActivitySession], files: &[ActivityFile], note: &str) -> Value {
    json!({
        "title": "Project activity",
        "sessions": sessions,
        "files": files,
        "note": note,
    })
}

/// The session `MAX_LINEAGE_DEPTH` parent links up from `session` at most,
/// stopping at the first one without a parent.
async fn lineage_root(
    host: &dyn HostRuntime,
    mut session: SessionId,
    mut parent: Option<SessionId>,
) -> Result<SessionId, HostError> {
    for _ in 0..MAX_LINEAGE_DEPTH {
        let Some(next) = parent else {
            return Ok(session);
        };
        session = next;
        parent = host
            .session_store()
            .session_metadata(session)
            .await?
            .and_then(|meta| meta.parent);
    }
    Ok(session)
}
