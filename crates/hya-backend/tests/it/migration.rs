//! End-to-end integration tests for offline migration and SHA-256 rollback.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use hya_backend::app::bundle_registry::{
    BundleInstallCandidate, BundleRegistry, NamespaceInstallPolicy,
};
use hya_backend::migration::backup::{file_sha256, sha256_hex, verify_backup_manifest};
use hya_backend::migration::bundle_ids::user_bundle_config_path;
use hya_backend::migration::bundle_v1_to_v2::{
    BundleCheckStatus, DiagnosticSeverity, RegistryCheckStatus,
};
use hya_backend::migration::config_v1_to_v2::ConfigCheckStatus;
use hya_backend::migration::db_v1_to_v2::DbCheckStatus;
use hya_backend::migration::error::MigrationError;
use hya_backend::migration::tui_v1_to_v2::{
    PANEL_SUBAGENT_VIEWER, PANEL_SUBAGENTS, PANEL_WORKFLOWS, TuiCheckStatus,
};
use hya_backend::migration::{MigrationTargets, RunOptions, check_all, rollback, run_migration};
use hya_bundle::prepare::prepare_package;
use hya_bundle::{BundleSource, PreparedCatalog, SourceFile};
use hya_native_v3_wire::domain::{
    AgentName, MemberId, MessageId, OwnerRunId, PartId, Role, SessionId, ToolCallId,
};
use hya_store::SessionStore;

/// Bundle owning the v2 team, member, and handoff events.
const BUNDLE_MULTI_AGENT: &str = "hya/multi-agent";
use serde_json::{Value as JsonValue, json};
use sqlx::Connection as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "hya-migration-it-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// `hya` runs the migration CLI when invoked under the name `hya-migration`.
fn migration_bin(root: &Path) -> PathBuf {
    let link = root.join("bin/hya-migration");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(crate::common::hya_bin(), &link).unwrap();
    link
}

struct SeededV1Fixtures {
    targets: MigrationTargets,
    root_session: SessionId,
    child_session: SessionId,
    active_owner: OwnerRunId,
    tool_part: PartId,
    js_bundle_dir: PathBuf,
    md_bundle_dir: PathBuf,
    reserved_bundle_dir: PathBuf,
}

async fn seed_v1_database(db_path: &Path) -> (SessionId, SessionId, OwnerRunId, PartId) {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&opts).await.unwrap();

    // Exact v1 baseline schema (pre-Phase 0, with `resident_actor_claim`, no `schema_meta`,
    // no `bundle_claim` / `bundle_state`, and legacy `_sqlx_migrations` checksum).
    let v1_sql = r#"
CREATE TABLE _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
);
INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
VALUES (1, 'init', 1, X'01020304', 100);

CREATE TABLE session (
    id           BLOB PRIMARY KEY,
    parent_id    BLOB,
    agent        TEXT NOT NULL,
    model        TEXT NOT NULL,
    workdir      TEXT NOT NULL,
    title        TEXT,
    permission   TEXT NOT NULL DEFAULT '{}',
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    project_id   TEXT,
    kind         TEXT NOT NULL DEFAULT 'project' CHECK (kind IN ('project', 'temporary')),
    FOREIGN KEY (parent_id) REFERENCES session(id)
);
CREATE INDEX session_parent ON session(parent_id);
CREATE INDEX session_project ON session(project_id);

CREATE TABLE event_log (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id   BLOB NOT NULL,
    payload      TEXT NOT NULL,
    ts           INTEGER NOT NULL
);
CREATE INDEX event_log_session ON event_log(session_id);

CREATE TABLE saved_permission (
    id           TEXT PRIMARY KEY,
    project_id   TEXT NOT NULL,
    action       TEXT NOT NULL,
    resource     TEXT NOT NULL,
    time_created INTEGER,
    UNIQUE(project_id, action, resource)
);

CREATE TABLE resident_actor_claim (
    actor_id        BLOB PRIMARY KEY,
    root_session_id BLOB NOT NULL,
    epoch           INTEGER NOT NULL CHECK (epoch > 0),
    owner_run_id    BLOB NOT NULL CHECK (length(owner_run_id) = 16),
    state           TEXT NOT NULL CHECK (state IN ('active', 'released'))
);

CREATE TABLE agent_model_preference (
    agent_id    TEXT PRIMARY KEY NOT NULL,
    provider_id TEXT NOT NULL,
    model_id    TEXT NOT NULL
);

CREATE TABLE open_assistant_message (
    session_id BLOB NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (session_id, message_id)
) WITHOUT ROWID;

CREATE TABLE projection_snapshot (
    session_id      BLOB PRIMARY KEY,
    reducer_version INTEGER NOT NULL,
    last_seq        INTEGER NOT NULL,
    payload         BLOB NOT NULL
);

CREATE TABLE file_blob (
    session_id BLOB NOT NULL,
    hash       TEXT NOT NULL,
    size       INTEGER NOT NULL,
    content    BLOB NOT NULL,
    PRIMARY KEY (session_id, hash)
) WITHOUT ROWID;

CREATE TABLE project (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    archived   INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE project_root (
    project_id TEXT NOT NULL REFERENCES project(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    ord        INTEGER NOT NULL,
    PRIMARY KEY (project_id, ord),
    UNIQUE (project_id, path)
);

CREATE TABLE model_effort_preference (
    provider_id TEXT NOT NULL,
    model_id    TEXT NOT NULL,
    effort      TEXT NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (provider_id, model_id)
);

CREATE TABLE pending_resume (
    session_id        BLOB PRIMARY KEY,
    message_id        TEXT NOT NULL,
    prompt_message_id BLOB,
    created_at        INTEGER NOT NULL
);

CREATE TABLE agent_effort_preference (
    agent_id   TEXT NOT NULL PRIMARY KEY,
    effort     TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;
    sqlx::raw_sql(v1_sql).execute(&mut conn).await.unwrap();

    let root = SessionId::new();
    let child = SessionId::new();
    let released_child = SessionId::new();
    let active_owner = OwnerRunId::new();
    let released_owner = OwnerRunId::new();
    let msg_id = MessageId::new();
    let tool_part = PartId::new();
    let tool_call = ToolCallId::new();
    let member_id = MemberId::new();
    let wf_run = uuid::Uuid::now_v7();
    let project_id = hya_native_v3_wire::domain::ProjectId::new().to_string();

    // Seed project + project_root + permission + preferences + file_blob.
    sqlx::query("INSERT INTO project (id, name, created_at, updated_at, archived) VALUES (?, 'Demo', 1000, 1000, 0)")
        .bind(&project_id)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO project_root (project_id, path, ord) VALUES (?, '/work/demo', 0)")
        .bind(&project_id)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO saved_permission (id, project_id, action, resource, time_created) VALUES ('perm-1', ?, 'read', '/work/demo/**', 1000)")
        .bind(&project_id)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agent_model_preference (agent_id, provider_id, model_id) VALUES ('hya-main', 'openai', 'gpt-5')")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO model_effort_preference (provider_id, model_id, effort, updated_at) VALUES ('openai', 'gpt-5', 'high', 1000)")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agent_effort_preference (agent_id, effort, updated_at) VALUES ('hya-main', 'medium', 1000)")
        .execute(&mut conn)
        .await
        .unwrap();

    let blob_bytes = b"hello v1 blob".to_vec();
    let blob_hash = sha256_hex(&blob_bytes);
    sqlx::query("INSERT INTO file_blob (session_id, hash, size, content) VALUES (?, ?, ?, ?)")
        .bind(root.storage_key())
        .bind(&blob_hash)
        .bind(blob_bytes.len() as i64)
        .bind(&blob_bytes)
        .execute(&mut conn)
        .await
        .unwrap();

    // Seed root + child sessions.
    sqlx::query("INSERT INTO session (id, parent_id, agent, model, workdir, title, permission, created_at, updated_at, project_id, kind) VALUES (?, NULL, 'hya-main', 'hya/offline', '/work/demo', 'Root Session', '{}', 1000, 2000, ?, 'project')")
        .bind(root.storage_key())
        .bind(&project_id)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO session (id, parent_id, agent, model, workdir, title, permission, created_at, updated_at, project_id, kind) VALUES (?, ?, 'hya-task', 'hya/offline', '/work/demo', 'Child Session', '{}', 1100, 1900, ?, 'project')")
        .bind(child.storage_key())
        .bind(root.storage_key())
        .bind(&project_id)
        .execute(&mut conn)
        .await
        .unwrap();

    // Seed stale v1 projection_snapshot (must be dropped by migration).
    sqlx::query("INSERT INTO projection_snapshot (session_id, reducer_version, last_seq, payload) VALUES (?, 1, 5, X'deadbeef')")
        .bind(root.storage_key())
        .execute(&mut conn)
        .await
        .unwrap();

    // Seed v1 `resident_actor_claim` rows (1 active, 1 released).
    sqlx::query("INSERT INTO resident_actor_claim (actor_id, root_session_id, epoch, owner_run_id, state) VALUES (?, ?, 3, ?, 'active')")
        .bind(child.storage_key())
        .bind(root.storage_key())
        .bind(active_owner.as_uuid().as_bytes().as_slice())
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO resident_actor_claim (actor_id, root_session_id, epoch, owner_run_id, state) VALUES (?, ?, 1, ?, 'released')")
        .bind(released_child.storage_key())
        .bind(root.storage_key())
        .bind(released_owner.as_uuid().as_bytes().as_slice())
        .execute(&mut conn)
        .await
        .unwrap();

    // Seed v1 event_log: kernel events + ALL 4 v1 domain event families!
    let root_events: Vec<JsonValue> = vec![
        // Kernel events
        json!({
            "type": "session_created",
            "session": root,
            "parent": null,
            "agent": "hya-main",
            "model": "hya/offline",
            "workdir": "/work/demo",
            "project_id": project_id,
            "kind": "project"
        }),
        json!({
            "type": "message_started",
            "session": root,
            "message": msg_id,
            "role": Role::Assistant,
            "agent": "hya-main",
            "model": "hya/offline"
        }),
        json!({
            "type": "tool_input_start",
            "session": root,
            "message": msg_id,
            "part": tool_part,
            "call": tool_call,
            "name": "read"
        }),
        // hya/compaction v1 events
        json!({
            "type": "context_evicted",
            "session": root,
            "evicted_parts": 1,
            "parts": [{"part": tool_part, "notice": "[moved to artifact://abc]"}],
            "tokens_before": 9000,
            "tokens_after": 3000,
            "threshold": 8000
        }),
        json!({
            "type": "context_status",
            "session": root,
            "tokens": 3000,
            "source": "estimate",
            "mode": "auto",
            "threshold": 8000
        }),
        // hya/workflow v1 events
        json!({
            "type": "workflow_selected",
            "session": root,
            "workflow": {
                "source": "bundle:hya/plan-impl-review",
                "name": "plan-impl-review",
                "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            }
        }),
        json!({
            "type": "workflow_run_started",
            "session": root,
            "run": wf_run,
            "workflow": {
                "source": "bundle:hya/plan-impl-review",
                "name": "plan-impl-review",
                "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            },
            "request_hash": "abc123",
            "owner": active_owner,
            "stages": [{
                "id": "plan",
                "title": "Plan",
                "agent": "hya-task",
                "mode": "once",
                "level": 0
            }]
        }),
        json!({
            "type": "workflow_stage_started",
            "session": root,
            "run": wf_run,
            "stage": "plan"
        }),
        json!({
            "type": "workflow_stage_member_linked",
            "session": root,
            "run": wf_run,
            "stage": "plan",
            "member": member_id,
            "role": "worker",
            "iteration": 0
        }),
        json!({
            "type": "workflow_stage_finished",
            "session": root,
            "run": wf_run,
            "stage": "plan",
            "status": "completed"
        }),
        json!({
            "type": "workflow_run_finished",
            "session": root,
            "run": wf_run,
            "status": "completed",
            "error": null
        }),
        // hya/multi-agent v1 events
        json!({
            "type": "session_status",
            "session": root,
            "status": {"busy": false}
        }),
        json!({
            "type": "member_spawned",
            "session": root,
            "member": member_id,
            "child": child,
            "subagent_type": AgentName::new("hya-task"),
            "description": "implement feature",
            "depth": 1,
            "directive": "build it",
            "tool_call": tool_call
        }),
        json!({
            "type": "member_status_changed",
            "session": root,
            "member": member_id,
            "status": "running"
        }),
        json!({
            "type": "agent_registered",
            "session": root,
            "agent_session": root,
            "handle": "main",
            "agent_type": AgentName::new("hya-main"),
            "mode": "transient"
        }),
        json!({
            "type": "agent_registered",
            "session": root,
            "agent_session": child,
            "handle": "worker-1",
            "parent": "main",
            "agent_type": AgentName::new("hya-task"),
            "mode": "resident"
        }),
        json!({
            "type": "agent_activity_changed",
            "session": root,
            "handle": "main/worker-1",
            "status": "working",
            "current_task": "writing tests"
        }),
        json!({
            "type": "resident_work_started",
            "session": root,
            "actor_session": child,
            "handle": "main/worker-1",
            "epoch": 3,
            "inbox_through": 1
        }),
        json!({
            "type": "agent_heartbeat",
            "session": root,
            "handle": "main/worker-1",
            "heartbeat_ms": 1700000000000u64
        }),
        json!({
            "type": "resident_work_finished",
            "session": root,
            "handle": "main/worker-1",
            "epoch": 3,
            "inbox_through": 1
        }),
        // hya/agent-channels v1 events
        json!({
            "type": "channel_created",
            "session": root,
            "channel": "dm-main-worker-1",
            "kind": "dm",
            "unit": null,
            "members": ["main", "main/worker-1"]
        }),
        json!({
            "type": "channel_joined",
            "session": root,
            "channel": "dm-main-worker-1",
            "member": "main/worker-1"
        }),
        json!({
            "type": "mail_sent",
            "session": root,
            "from": "main",
            "to": {"kind": "channel", "id": "dm-main-worker-1"},
            "kind": "message",
            "body": "please verify"
        }),
        json!({
            "type": "mail_consumed",
            "session": root,
            "handle": "main/worker-1",
            "through": 1
        }),
        json!({
            "type": "subagent_reported",
            "session": root,
            "member": member_id,
            "child": child,
            "handle": "main/worker-1",
            "outcome": "done",
            "report": "all green"
        }),
        json!({
            "type": "member_finished",
            "session": root,
            "member": member_id,
            "status": "completed",
            "summary": "all green",
            "child": child
        }),
        json!({
            "type": "agent_restarted",
            "session": root,
            "handle": "main/worker-1",
            "child": child,
            "epoch": 4
        }),
        json!({
            "type": "agent_archived",
            "session": root,
            "handle": "main/worker-1",
            "child": child,
            "reason": "reported"
        }),
    ];

    let mut ts = 1000i64;
    for ev in root_events {
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, ?)")
            .bind(root.storage_key())
            .bind(serde_json::to_string(&ev).unwrap())
            .bind(ts)
            .execute(&mut conn)
            .await
            .unwrap();
        ts += 10;
    }

    // Child session events including `handoff_committed`.
    let child_events: Vec<JsonValue> = vec![
        json!({
            "type": "session_created",
            "session": child,
            "parent": root,
            "agent": "hya-task",
            "model": "hya/offline",
            "workdir": "/work/demo",
            "project_id": project_id,
            "kind": "project"
        }),
        json!({
            "type": "handoff_committed",
            "session": child,
            "handle": "main/worker-1",
            "generation": 2,
            "doc": "1. Goal\nFinished migration verification.",
            "degraded": false
        }),
    ];
    for ev in child_events {
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, ?)")
            .bind(child.storage_key())
            .bind(serde_json::to_string(&ev).unwrap())
            .bind(ts)
            .execute(&mut conn)
            .await
            .unwrap();
        ts += 10;
    }

    conn.close().await.unwrap();
    (root, child, active_owner, tool_part)
}

async fn seed_all_v1_fixtures(root: &Path) -> SeededV1Fixtures {
    let config_dir = root.join("config");
    let state_dir = root.join("state");
    let data_dir = root.join("data");
    let bundles_dir = root.join("project/.hya/bundles");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&bundles_dir).unwrap();

    let db_path = state_dir.join("sessions.db");
    let (root_session, child_session, active_owner, tool_part) = seed_v1_database(&db_path).await;

    // 2. Realistic v1 config.yaml
    let config_path = config_dir.join("config.yaml");
    let v1_config = r#"default_model: hya/offline
providers: {}
mcp: {}
plugins: {}
bundles:
  builtin:
    profile: full
    enable:
      - base-tools
      - plan-impl-review
      - code-mode
    disable:
      - network-tools
      - goal-loop
      - channel-tools
tools:
  code:
    mode: with_tools
  websearch:
    enabled: true
    provider: exa
  webfetch:
    enabled: false
lsp:
  rust:
    command: ["rust-analyzer"]
formatter:
  rustfmt:
    command: ["rustfmt"]
subagents:
  max_concurrency: 6
  per_run_budget: 24
goal:
  evaluator_model: openai/gpt-5
compaction:
  keep_recent: 8
  summary_max_tokens: 1500
  token_accounting: estimate
permission:
  model: default
  rules: []
"#;
    fs::write(&config_path, v1_config).unwrap();

    // 3. Realistic v1 tui.toml
    let tui_toml_path = config_dir.join("tui.toml");
    let v1_tui_toml = r#"version = 1
preset = "workspace"

[subagents]
enabled = true

[workflows]
enabled = true

[presets.dev]
extends = "dock"

[presets.dev.subagents]
enabled = false

[presets.dev.layout]
panes = ["conversation", "subagents", "workflows"]
"#;
    fs::write(&tui_toml_path, v1_tui_toml).unwrap();

    // 4. Realistic v1 tui.json (legacy v3 binary paneLayout + legacy extension bundle ids)
    let tui_json_path = config_dir.join("tui.json");
    let v1_tui_json = json!({
        "theme": "hya",
        "vim": true,
        "extensionEnabled": {
            "hya/channel-tools": true,
            "hya/plan-impl-review": false,
            "hya/code-mode": true
        },
        "extensionTrusted": {
            "network-tools": true
        },
        "paneLayout": {
            "version": 3,
            "active": "pane-1",
            "root": {
                "type": "split",
                "axis": "vertical",
                "weight": 0.7,
                "first": {
                    "type": "split",
                    "axis": "horizontal",
                    "weight": 0.8,
                    "first": { "type": "pane", "id": "pane-6", "kind": "conversation" },
                    "second": {
                        "type": "split",
                        "axis": "horizontal",
                        "weight": 0.2,
                        "first": { "type": "pane", "id": "pane-7", "kind": "activity" },
                        "second": { "type": "pane", "id": "pane-1", "kind": "composer" }
                    }
                },
                "second": {
                    "type": "split",
                    "axis": "horizontal",
                    "weight": 0.5,
                    "first": { "type": "pane", "id": "pane-2", "kind": "subagents" },
                    "second": {
                        "type": "split",
                        "axis": "horizontal",
                        "weight": 0.5,
                        "first": { "type": "pane", "id": "pane-3", "kind": "subagent-viewer", "session": child_session.to_string() },
                        "second": { "type": "pane", "id": "pane-4", "kind": "workflows" }
                    }
                }
            }
        }
    });
    fs::write(
        &tui_json_path,
        format!("{}\n", serde_json::to_string_pretty(&v1_tui_json).unwrap()),
    )
    .unwrap();

    // 5. Realistic v1 user bundles under `.hya/bundles/`
    let js_bundle_dir = bundles_dir.join("acme-js");
    fs::create_dir_all(js_bundle_dir.join("ext")).unwrap();
    fs::create_dir_all(js_bundle_dir.join("data")).unwrap();
    fs::write(
        js_bundle_dir.join("bundle.yaml"),
        r#"kind: Bundle
schema_version: 1
version_ref: backend
identity:
  id: acme/js-helper
  version: 0.0.0
  publisher: acme
extensions:
  js:
    - id: entry
      path: ext/index.ts
  files:
    - id: notes
      path: data/notes.txt
    - id: exposure
      path: exposure.yaml
"#,
    )
    .unwrap();
    fs::write(js_bundle_dir.join("ext/index.ts"), "export default {}\n").unwrap();
    fs::write(js_bundle_dir.join("data/notes.txt"), "hello asset\n").unwrap();
    fs::write(js_bundle_dir.join("exposure.yaml"), "scheme: legacy\n").unwrap();

    let md_bundle_dir = bundles_dir.join("acme-md");
    fs::create_dir_all(&md_bundle_dir).unwrap();
    fs::write(
        md_bundle_dir.join("bundle.hya.md"),
        r#"---
kind: Bundle
identity:
  id: acme/md-agent
  version: 1.0.0
  publisher: acme
agents:
  - id: acme-reviewer
    description: Markdown bundle agent
    role: subagent
---
Review the diff carefully.
"#,
    )
    .unwrap();

    let reserved_bundle_dir = bundles_dir.join("acme-reserved");
    fs::create_dir_all(reserved_bundle_dir.join("tools")).unwrap();
    fs::write(
        reserved_bundle_dir.join("bundle.yaml"),
        r#"kind: Bundle
schema_version: 1
identity:
  id: acme/reserved-tools
  version: 1.0.0
  publisher: acme
resources:
  tools:
    - id: todo
      path: tools/todo.yaml
"#,
    )
    .unwrap();
    fs::write(
        reserved_bundle_dir.join("tools/todo.yaml"),
        "description: bad override\n",
    )
    .unwrap();

    // 6. Realistic v1 `registry.sqlite3` with a v1 prepared catalog row containing `exposure.yaml`
    //    and legacy disabled bundle IDs.
    let registry_path = data_dir.join("registry.sqlite3");
    {
        let registry = BundleRegistry::connect(&registry_path.to_string_lossy())
            .await
            .unwrap();
        let valid_v2 = prepare_package(BundleSource::new(
            "acme/installed",
            vec![SourceFile::new(
                "bundle.yaml",
                "kind: Bundle\nschema_version: 2\nidentity: { id: acme/installed, version: 1.0.0, publisher: acme }\n",
            )],
        ))
        .unwrap();
        registry
            .install(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                BundleInstallCandidate {
                    source_digest: [7u8; 32],
                    prepared_digest: valid_v2.digest().to_owned(),
                    prepared_bytes: valid_v2.bytes().to_vec(),
                    installed_at: 1000,
                },
            )
            .await
            .unwrap();
        registry
            .set_bundle_enabled("hya/network-tools", false)
            .await
            .unwrap();
        registry
            .set_bundle_enabled("hya/goal-loop", false)
            .await
            .unwrap();
        registry
            .set_bundle_enabled("hya/code-mode", false)
            .await
            .unwrap();
    }
    // Mutate the installed row into a simulated legacy v1 prepared payload (`format_version: 3`
    // with the removed `workflow: null`, which fails strict v2 PreparedCatalog::decode until
    // `hya-migration` upgrades it).
    {
        let opts = SqliteConnectOptions::new()
            .filename(&registry_path)
            .create_if_missing(false);
        let mut conn = SqliteConnection::connect_with(&opts).await.unwrap();
        let raw_bytes: Vec<u8> = sqlx::query_scalar(
            "SELECT prepared_bytes FROM installed_bundle WHERE bundle_id = 'acme/installed'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let mut doc: JsonValue = serde_json::from_slice(&raw_bytes).unwrap();
        doc["format_version"] = json!(3);
        doc["workflow"] = JsonValue::Null;
        let mutated = serde_json::to_vec(&doc).unwrap();
        let mutated_digest = sha256_hex(&mutated);
        sqlx::query("UPDATE installed_bundle SET prepared_bytes = ?, prepared_digest = ? WHERE bundle_id = 'acme/installed'")
            .bind(&mutated)
            .bind(&mutated_digest)
            .execute(&mut conn)
            .await
            .unwrap();
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&mut conn)
            .await;
        let _ = sqlx::query("PRAGMA journal_mode = DELETE")
            .execute(&mut conn)
            .await;
        conn.close().await.unwrap();
        let _ = fs::remove_file(format!("{}-wal", registry_path.display()));
        let _ = fs::remove_file(format!("{}-shm", registry_path.display()));
    }

    SeededV1Fixtures {
        targets: MigrationTargets {
            db: db_path,
            config: config_path,
            tui_toml: tui_toml_path,
            tui_json: tui_json_path,
            registry: registry_path,
            bundles_dirs: vec![bundles_dir],
            auth_dir: config_dir.join("auth"),
            auth_json: root.join("data/auth.json"),
            tui_state: state_dir.join("tui-state.json"),
            model_cache_db: root.join("cache/model_cache.db"),
        },
        root_session,
        child_session,
        active_owner,
        tool_part,
        js_bundle_dir,
        md_bundle_dir,
        reserved_bundle_dir,
    }
}

fn snapshot_hashes(paths: &[&Path]) -> BTreeMap<PathBuf, String> {
    paths
        .iter()
        .map(|p| ((*p).to_path_buf(), file_sha256(p).unwrap().0))
        .collect()
}

#[tokio::test]
async fn imported_project_activity_uses_event_timestamps_and_excludes_empty_sessions() {
    let ws = TempWorkspace::new("project-activity");
    let db = ws.root.join("sessions.db");
    let (root, child, _, _) = seed_v1_database(&db).await;
    let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&db))
        .await
        .unwrap();
    let empty = SessionId::new();
    sqlx::query(
        "INSERT INTO session (id, agent, model, workdir, created_at, updated_at, project_id, kind)
         SELECT ?, agent, model, workdir, created_at, updated_at, project_id, kind
         FROM session WHERE id = ?",
    )
    .bind(empty.storage_key())
    .bind(root.storage_key())
    .execute(&mut conn)
    .await
    .unwrap();
    let (project, metadata_ts, event_ts): (String, i64, i64) = sqlx::query_as(
        "SELECT project_id, updated_at,
                (SELECT MAX(ts) FROM event_log WHERE session_id = session.id)
         FROM session WHERE id = ?",
    )
    .bind(root.storage_key())
    .fetch_one(&mut conn)
    .await
    .unwrap();
    let project = project
        .parse::<hya_native_v3_wire::domain::ProjectId>()
        .unwrap();
    assert!(event_ts < metadata_ts);
    conn.close().await.unwrap();

    let report = hya_backend::migration::db_v1_to_v2::migrate_db(&db, false)
        .await
        .unwrap();
    assert!(report.migrated);

    let store = SessionStore::connect_read_only(db.to_str().unwrap())
        .await
        .unwrap();
    let recent = store
        .project_session_changes(project, event_ts + 1, 10, Some(child))
        .await
        .unwrap();
    assert!(
        recent.is_empty(),
        "metadata timestamps cannot make sessions recent"
    );
    let recent = store
        .project_session_changes(project, i64::MIN, 10, Some(child))
        .await
        .unwrap();
    assert_eq!(
        recent,
        [hya_native_v3_wire::domain::ProjectSessionChange {
            session: root,
            updated_ms: event_ts
        }]
    );
}

#[tokio::test]
async fn full_v1_migration_runtime_verification_and_sha256_rollback() {
    let ws = TempWorkspace::new("full");
    let seeded = seed_all_v1_fixtures(&ws.root).await;

    let js_manifest = seeded.js_bundle_dir.join("bundle.yaml");
    let js_exposure = seeded.js_bundle_dir.join("exposure.yaml");
    let md_manifest = seeded.md_bundle_dir.join("bundle.hya.md");
    let reserved_manifest = seeded.reserved_bundle_dir.join("bundle.yaml");

    let tracked_originals: Vec<&Path> = vec![
        &seeded.targets.db,
        &seeded.targets.config,
        &seeded.targets.tui_toml,
        &seeded.targets.tui_json,
        &seeded.targets.registry,
        &js_manifest,
        &js_exposure,
        &md_manifest,
        &reserved_manifest,
    ];
    let pre_hashes = snapshot_hashes(&tracked_originals);

    // -----------------------------------------------------------------------
    // 1. `check` — read-only inspection detects every v1 artifact
    // -----------------------------------------------------------------------
    let check_before = check_all(&seeded.targets).await.unwrap();
    assert!(check_before.needs_migration);
    assert_eq!(check_before.db.status, DbCheckStatus::NeedsMigration);
    assert!(check_before.db.has_resident_actor_claim);
    assert_eq!(check_before.db.resident_claim_rows, 2);
    assert_eq!(check_before.db.legacy_domain_events, 26);
    assert_eq!(
        check_before.config.status,
        ConfigCheckStatus::NeedsMigration
    );
    assert_eq!(
        check_before.tui.tui_toml_status,
        TuiCheckStatus::NeedsMigration
    );
    assert_eq!(
        check_before.tui.tui_json_status,
        TuiCheckStatus::NeedsMigration
    );
    assert_eq!(
        check_before.bundles.registry.status,
        RegistryCheckStatus::NeedsMigration
    );
    assert_eq!(check_before.bundles.registry.unreadable_v1_rows, 1);
    assert_eq!(check_before.bundles.registry.legacy_disabled_ids, 3);
    assert_eq!(check_before.bundles.manifests.len(), 3);
    assert!(
        check_before
            .bundles
            .manifests
            .iter()
            .all(|m| m.status == BundleCheckStatus::NeedsMigration)
    );
    // Reserved tool `todo` must emit an Error diagnostic.
    let reserved_check = check_before
        .bundles
        .manifests
        .iter()
        .find(|m| m.manifest_path == reserved_manifest)
        .unwrap();
    assert!(
        reserved_check
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("todo"))
    );
    // `exposure.yaml` must emit a Warning diagnostic.
    let js_check = check_before
        .bundles
        .manifests
        .iter()
        .find(|m| m.manifest_path == js_manifest)
        .unwrap();
    assert!(
        js_check
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning
                && d.message.contains("exposure.yaml"))
    );

    // Verify `check` wrote NOTHING.
    assert_eq!(snapshot_hashes(&tracked_originals), pre_hashes);

    // Confirm v2 `hya-store` rejects the unmigrated v1 database!
    assert!(
        SessionStore::connect_read_only(&seeded.targets.db.to_string_lossy())
            .await
            .is_err(),
        "unmigrated v1 DB must fail fast in v2 hya-store"
    );

    // -----------------------------------------------------------------------
    // 2. `run --dry-run` — simulates everything without touching disk
    // -----------------------------------------------------------------------
    let backup_dir = ws.root.join("backup-snapshot");
    let dry_report = run_migration(
        &seeded.targets,
        &RunOptions {
            dry_run: true,
            backup_dir: Some(backup_dir.clone()),
        },
    )
    .await
    .unwrap();
    assert!(dry_report.dry_run);
    assert!(dry_report.backup_dir.is_none());
    assert!(!backup_dir.exists());
    assert!(!dry_report.db.migrated);
    assert_eq!(dry_report.db.events_rewritten, 26);
    assert_eq!(dry_report.db.claims_migrated, 2);
    assert!(!dry_report.config.migrated);
    assert!(
        dry_report
            .v3_files
            .iter()
            .any(|file| file.path.ends_with("config.toml"))
    );
    assert!(
        dry_report
            .v3_files
            .iter()
            .all(|file| !file.path.ends_with("config.yml"))
    );
    assert_eq!(snapshot_hashes(&tracked_originals), pre_hashes);
    assert!(!user_bundle_config_path(&seeded.targets.config, "hya/network").exists());

    // -----------------------------------------------------------------------
    // 3. `run` — writes SHA-256 backup manifest, then migrates atomically
    // -----------------------------------------------------------------------
    let run_report = run_migration(
        &seeded.targets,
        &RunOptions {
            dry_run: false,
            backup_dir: Some(backup_dir.clone()),
        },
    )
    .await
    .unwrap();
    assert!(!run_report.dry_run);
    assert_eq!(run_report.backup_dir.as_deref(), Some(backup_dir.as_path()));
    assert!(run_report.db.migrated);
    assert_eq!(run_report.db.events_rewritten, 26);
    assert_eq!(run_report.db.claims_migrated, 2);
    assert!(run_report.db.integrity_ok);
    assert!(run_report.db.store_verified);
    assert!(run_report.config.migrated);
    assert!(run_report.tui.tui_toml_migrated);
    assert!(run_report.tui.tui_json_migrated);
    assert!(run_report.bundles.registry_migrated);
    assert_eq!(run_report.bundles.registry_rows_upgraded, 1);
    assert_eq!(run_report.bundles.registry_disabled_remapped, 3);
    assert_eq!(run_report.bundles.manifests_migrated.len(), 3);

    let verified_manifest = verify_backup_manifest(&backup_dir).unwrap();
    assert!(verified_manifest.entries.iter().any(|e| e.existed));
    assert!(verified_manifest.entries.iter().any(|e| !e.existed));

    // Re-running `check` after migration must show everything is now v2!
    let check_after = check_all(&seeded.targets).await.unwrap();
    assert!(
        !check_after.needs_migration,
        "expected already-v2: {check_after:#?}"
    );
    assert_eq!(check_after.db.status, DbCheckStatus::AlreadyV2);
    assert_eq!(check_after.config.status, ConfigCheckStatus::UpToDate);
    assert_eq!(check_after.tui.tui_toml_status, TuiCheckStatus::AlreadyV2);
    assert_eq!(check_after.tui.tui_json_status, TuiCheckStatus::NotFound);
    assert_eq!(
        check_after.bundles.registry.status,
        RegistryCheckStatus::AlreadyV2
    );
    assert!(
        check_after
            .bundles
            .manifests
            .iter()
            .all(|m| m.status == BundleCheckStatus::AlreadyV2)
    );

    // -----------------------------------------------------------------------
    // 4. Verify v2 `hya-store` opens & replays all migrated sessions/claims
    // -----------------------------------------------------------------------
    {
        let store = SessionStore::connect(&seeded.targets.db.to_string_lossy())
            .await
            .unwrap();
        let root_envelopes = store.replay(seeded.root_session).await.unwrap();
        assert_eq!(root_envelopes.len(), 28);

        // Bundle events replay as their bundles' raw records; each bundle's
        // reducer folds them when that bundle is enabled.
        let extension_in =
            |envelopes: &[hya_native_v3_wire::domain::Envelope], owner: &str, kind: &str| {
                envelopes
                    .iter()
                    .find_map(|envelope| match &envelope.event {
                        hya_native_v3_wire::domain::Event::Extension {
                            bundle,
                            kind: k,
                            payload,
                            ..
                        } if bundle == owner && k == kind => Some(payload.clone()),
                        _ => None,
                    })
                    .unwrap()
            };
        let extension = |owner: &str, kind: &str| extension_in(&root_envelopes, owner, kind);
        let compaction = |kind: &str| extension("hya/compaction", kind);
        let ctx_status = compaction("context_status");
        assert_eq!(ctx_status["tokens"], 3000);
        assert_eq!(ctx_status["threshold"], 8000);
        assert_eq!(
            compaction("context_evicted")["parts"],
            json!([{"part": seeded.tool_part, "notice": "[moved to artifact://abc]"}])
        );

        assert_eq!(
            extension("hya/workflow", "workflow_selected")["workflow"]["name"],
            "plan-impl-review"
        );
        assert_eq!(
            extension("hya/workflow", "workflow_run_started")["workflow"]["name"],
            "plan-impl-review"
        );
        assert_eq!(
            extension("hya/workflow", "workflow_run_finished")["status"],
            "completed"
        );

        // Multi-agent members, roster and archive; the team's mail.
        let multi_agent = |kind: &str| extension(BUNDLE_MULTI_AGENT, kind);
        let channels = |kind: &str| extension("hya/agent-channels", kind);
        assert_eq!(multi_agent("member_finished")["summary"], "all green");
        assert_eq!(multi_agent("agent_archived")["handle"], "main/worker-1");
        assert_eq!(channels("channel_created")["channel"], "dm-main-worker-1");
        assert_eq!(channels("mail_sent")["body"], "please verify");

        // Child handoff
        let child_envelopes = store.replay(seeded.child_session).await.unwrap();
        let handoff = extension_in(&child_envelopes, BUNDLE_MULTI_AGENT, "handoff_committed");
        assert_eq!(handoff["generation"], 2);
        assert!(
            handoff["doc"]
                .as_str()
                .unwrap()
                .contains("Finished migration verification.")
        );

        // `resident_actor_claim` -> `bundle_claim` + `bundle_state`
        let active_claim = store
            .get_bundle_claim_at(
                hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS,
                &seeded.child_session.to_string(),
                hya_native_v3_wire::domain::now_millis(),
            )
            .await
            .unwrap()
            .expect("active migrated claim must be readable via v2 bundle_claim");
        assert_eq!(active_claim.epoch, 3);
        assert_eq!(
            active_claim.owner,
            seeded.active_owner.as_uuid().to_string()
        );
        assert_eq!(
            active_claim.metadata["root_session_id"],
            json!(seeded.root_session.to_string())
        );
        assert_eq!(active_claim.metadata["holder"], json!(BUNDLE_MULTI_AGENT));

        let provenance: JsonValue = serde_json::from_slice(
            &store
                .get_scoped_bundle_state_entry(
                    BUNDLE_MULTI_AGENT,
                    "",
                    "migration/v1_resident_claims",
                )
                .await
                .unwrap()
                .expect("bundle_state provenance must be recorded")
                .value,
        )
        .unwrap();
        assert_eq!(provenance["migrated_claims"], json!(2));

        // Projects & permissions preserved
        let projects = store.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project.name, "Demo");
        let _ = store
            .drain_for_exit(std::time::Duration::from_secs(2))
            .await;
    }

    // -----------------------------------------------------------------------
    // 5. Verify v1 configuration is carried through to v3.
    {
        let path = seeded.targets.config.with_file_name("config.toml");
        let report = hya_backend::app::config::load_effective_config(&path, &[]).unwrap();
        let cfg = &report.table;
        assert_eq!(cfg["schema_version"].as_integer(), Some(3));
        assert_eq!(cfg["tools"]["code"]["mode"].as_str(), Some("with_tools"));
        assert_eq!(
            cfg["context"]["token_accounting"].as_str(),
            Some("estimate")
        );
        let net = report.settings.bundle_config_json("hya/network");
        assert_eq!(net["websearch"]["provider"], "exa");
        assert_eq!(net["webfetch"]["enabled"], false);
        let coding = report.settings.bundle_config_json("hya/coding-extras");
        assert_eq!(coding["lsp"]["rust"]["command"][0], "rust-analyzer");
        assert_eq!(coding["formatter"]["rustfmt"]["command"][0], "rustfmt");
        let goal = report.settings.bundle_config_json("hya/goal");
        assert_eq!(goal["goal"]["evaluator_model"], "openai/gpt-5");
        let compaction = report.settings.bundle_config_json("hya/compaction");
        assert_eq!(compaction["compaction"]["keep_recent"], 8);
        assert!(compaction["compaction"].get("token_accounting").is_none());
        let agents = report.settings.bundle_config_json("hya/multi-agent");
        assert_eq!(agents["subagents"]["max_concurrency"], 6);
    }

    // -----------------------------------------------------------------------
    // 6. Verify v2 `tui.toml` and `tui.json`
    // -----------------------------------------------------------------------
    {
        let tui_toml_text = fs::read_to_string(&seeded.targets.tui_toml).unwrap();
        let toml_tbl: toml::Table = toml::from_str(&tui_toml_text).unwrap();
        assert_eq!(toml_tbl["version"].as_integer(), Some(2));
        assert!(toml_tbl.get("subagents").is_none());
        assert!(toml_tbl.get("workflows").is_none());
        assert_eq!(
            toml_tbl["panes"][PANEL_SUBAGENTS]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            toml_tbl["panes"][PANEL_WORKFLOWS]["enabled"].as_bool(),
            Some(true)
        );
        let dev_layout = toml_tbl["presets"]["dev"]["layout"]["panes"]
            .as_array()
            .unwrap();
        assert_eq!(dev_layout[1].as_str(), Some(PANEL_SUBAGENTS));
        assert_eq!(dev_layout[2].as_str(), Some(PANEL_WORKFLOWS));

        let tui_json: JsonValue =
            serde_json::from_str(&fs::read_to_string(&seeded.targets.tui_state).unwrap()).unwrap();
        assert_eq!(tui_json["paneLayout"]["version"], json!(4));
        assert_eq!(tui_json["paneLayout"]["root"]["type"], json!("split"));
        assert_eq!(tui_json["paneLayout"]["root"]["direction"], json!("row"));

        // Collect all leaves from migrated v4 tree
        let mut panels = Vec::new();
        let mut viewer_session = None;
        fn walk_leaves(
            node: &JsonValue,
            panels: &mut Vec<(String, Option<String>)>,
            viewer_session: &mut Option<String>,
        ) {
            if node["type"] == "pane" {
                let kind = node["kind"].as_str().unwrap_or("").to_owned();
                let panel = node
                    .get("panel")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned);
                if panel.as_deref() == Some(PANEL_SUBAGENT_VIEWER) {
                    *viewer_session = node
                        .get("session")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                }
                panels.push((kind, panel));
            } else if let Some(children) = node.get("children").and_then(JsonValue::as_array) {
                for c in children {
                    walk_leaves(&c["node"], panels, viewer_session);
                }
            }
        }
        walk_leaves(
            &tui_json["paneLayout"]["root"],
            &mut panels,
            &mut viewer_session,
        );
        assert!(panels.contains(&("extension".to_owned(), Some(PANEL_SUBAGENTS.to_owned()))));
        assert!(panels.contains(&(
            "extension".to_owned(),
            Some(PANEL_SUBAGENT_VIEWER.to_owned())
        )));
        assert!(panels.contains(&("extension".to_owned(), Some(PANEL_WORKFLOWS.to_owned()))));
        assert_eq!(
            viewer_session.as_deref(),
            Some(seeded.child_session.to_string().as_str())
        );

        assert_eq!(
            tui_json["extensionEnabled"]["hya/agent-channels"],
            json!(true)
        );
        assert_eq!(tui_json["extensionEnabled"]["hya/workflow"], json!(false));
        assert!(tui_json["extensionEnabled"].get("hya/code-mode").is_none());
        assert_eq!(tui_json["extensionTrusted"]["hya/network"], json!(true));
    }

    // -----------------------------------------------------------------------
    // 7. Verify v2 `hya-bundle` and `hya_backend::app::BundleRegistry` load upgraded artifacts
    // -----------------------------------------------------------------------
    {
        let js_prepared =
            prepare_package(BundleSource::read_directory(&seeded.js_bundle_dir).unwrap())
                .expect("upgraded v2 JS bundle must prepare cleanly in hya-bundle");
        assert_eq!(js_prepared.bundles()[0].identity().id, "acme/js-helper");

        let md_prepared =
            prepare_package(BundleSource::read_directory(&seeded.md_bundle_dir).unwrap())
                .expect("upgraded v2 Markdown bundle must prepare cleanly in hya-bundle");
        assert_eq!(md_prepared.bundles()[0].identity().id, "acme/md-agent");

        let registry = BundleRegistry::connect(&seeded.targets.registry.to_string_lossy())
            .await
            .unwrap();
        let snap = registry.snapshot().await.unwrap();
        assert!(
            snap.unreadable.is_empty(),
            "migrated registry must have 0 unreadable rows"
        );
        assert_eq!(snap.bundles.len(), 1);
        assert!(
            PreparedCatalog::decode(
                &snap.bundles[0].prepared_bytes,
                &snap.bundles[0].prepared_digest
            )
            .is_ok()
        );
        let disabled = registry.disabled_bundle_ids().await.unwrap();
        assert!(disabled.contains("hya/network"));
        assert!(disabled.contains("hya/goal"));
        assert!(disabled.contains("hya/loop"));
        assert!(!disabled.contains("hya/network-tools"));
        assert!(!disabled.contains("hya/code-mode"));
    }

    // -----------------------------------------------------------------------
    // 8. SHA-256 tamper protection + byte-exact `rollback`
    // -----------------------------------------------------------------------
    let first_backup_rel = verified_manifest
        .entries
        .iter()
        .find(|e| e.existed)
        .unwrap()
        .backup_rel_path
        .as_ref()
        .unwrap();
    let tampered_file = backup_dir.join(first_backup_rel);
    let saved_backup_bytes = fs::read(&tampered_file).unwrap();
    let mut corrupted = saved_backup_bytes.clone();
    corrupted[0] ^= 0xFF;
    fs::write(&tampered_file, &corrupted).unwrap();

    assert!(
        !js_exposure.exists(),
        "legacy exposure.yaml must be removed during v2 upgrade"
    );
    let post_live: Vec<&Path> = tracked_originals
        .iter()
        .copied()
        .filter(|p| p.exists())
        .collect();
    let post_migration_hashes = snapshot_hashes(&post_live);
    let err = rollback(&backup_dir).unwrap_err();
    assert!(
        matches!(err, MigrationError::BackupVerification(_)),
        "expected BackupVerification error, got: {err}"
    );
    // Live files must be untouched when rollback verification fails!
    assert_eq!(snapshot_hashes(&post_live), post_migration_hashes);
    assert!(!js_exposure.exists());

    // Restore valid backup bytes and execute rollback!
    fs::write(&tampered_file, &saved_backup_bytes).unwrap();
    let rollback_report = rollback(&backup_dir).unwrap();
    assert_eq!(
        rollback_report.restored_files.len(),
        tracked_originals.len()
    );
    assert_eq!(rollback_report.removed_created_files.len(), 4);
    assert!(
        rollback_report
            .removed_created_files
            .iter()
            .any(|path| path.ends_with("permissions.toml"))
    );

    // Every original file must be byte-exact identical to pre-migration SHA-256!
    assert_eq!(snapshot_hashes(&tracked_originals), pre_hashes);
    // All newly created bundle config files must be removed!
    for bundle_id in [
        "hya/network",
        "hya/coding-extras",
        "hya/goal",
        "hya/compaction",
        "hya/multi-agent",
    ] {
        assert!(!user_bundle_config_path(&seeded.targets.config, bundle_id).exists());
    }
}

#[tokio::test]
async fn cli_binary_check_dry_run_run_and_rollback() {
    let ws = TempWorkspace::new("cli");
    let seeded = seed_all_v1_fixtures(&ws.root).await;
    let backup_dir = ws.root.join("cli-backup");
    let bin = migration_bin(&ws.root);

    let common_args = vec![
        "--db".to_owned(),
        seeded.targets.db.to_string_lossy().into_owned(),
        "--config".to_owned(),
        seeded.targets.config.to_string_lossy().into_owned(),
        "--tui-toml".to_owned(),
        seeded.targets.tui_toml.to_string_lossy().into_owned(),
        "--tui-json".to_owned(),
        seeded.targets.tui_json.to_string_lossy().into_owned(),
        "--registry".to_owned(),
        seeded.targets.registry.to_string_lossy().into_owned(),
        "--bundles-dir".to_owned(),
        seeded.targets.bundles_dirs[0]
            .to_string_lossy()
            .into_owned(),
    ];

    let pre_db_sha = file_sha256(&seeded.targets.db).unwrap().0;
    let pre_cfg_sha = file_sha256(&seeded.targets.config).unwrap().0;

    // 1. check --json
    let out = Command::new(&bin)
        .env("HYA_HOME", &ws.root)
        .env_remove("HYA_TUI_STATE")
        .arg("--json")
        .arg("check")
        .args(&common_args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let check_json: JsonValue = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(check_json["needs_migration"], json!(true));

    // 2. run --dry-run --json
    let out = Command::new(&bin)
        .env("HYA_HOME", &ws.root)
        .env_remove("HYA_TUI_STATE")
        .arg("--json")
        .arg("run")
        .arg("--dry-run")
        .args(&common_args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(file_sha256(&seeded.targets.db).unwrap().0, pre_db_sha);
    assert_eq!(file_sha256(&seeded.targets.config).unwrap().0, pre_cfg_sha);

    // 3. run --backup-dir <dir> --json
    let out = Command::new(&bin)
        .env("HYA_HOME", &ws.root)
        .env_remove("HYA_TUI_STATE")
        .arg("--json")
        .arg("run")
        .arg("--backup-dir")
        .arg(&backup_dir)
        .args(&common_args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run_json: JsonValue = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run_json["db"]["migrated"], json!(true));
    assert_eq!(run_json["db"]["store_verified"], json!(true));

    // 4. rollback --backup <dir> --json
    let out = Command::new(&bin)
        .env("HYA_HOME", &ws.root)
        .env_remove("HYA_TUI_STATE")
        .arg("--json")
        .arg("rollback")
        .arg("--backup")
        .arg(&backup_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rollback failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rb_json: JsonValue = serde_json::from_slice(&out.stdout).unwrap();
    assert!(rb_json["verified_files"].as_u64().unwrap() >= 8);
    assert_eq!(file_sha256(&seeded.targets.db).unwrap().0, pre_db_sha);
    assert_eq!(file_sha256(&seeded.targets.config).unwrap().0, pre_cfg_sha);
}

#[test]
fn all_26_v1_domain_event_tags_rewrite_into_valid_v2_extensions() {
    use hya_backend::migration::db_v1_to_v2::{legacy_event_bundle, rewrite_event_payload};

    let session = SessionId::new();
    let tags = [
        ("context_evicted", "hya/compaction"),
        ("context_status", "hya/compaction"),
        ("workflow_selected", "hya/workflow"),
        ("workflow_run_started", "hya/workflow"),
        ("workflow_stage_started", "hya/workflow"),
        ("workflow_stage_member_linked", "hya/workflow"),
        ("workflow_stage_route_outcome", "hya/workflow"),
        ("workflow_stage_finished", "hya/workflow"),
        ("workflow_run_finished", "hya/workflow"),
        ("mail_sent", "hya/agent-channels"),
        ("channel_joined", "hya/agent-channels"),
        ("channel_created", "hya/agent-channels"),
        ("mail_consumed", "hya/agent-channels"),
        ("session_status", "hya/multi-agent"),
        ("member_spawned", "hya/multi-agent"),
        ("member_status_changed", "hya/multi-agent"),
        ("member_finished", "hya/multi-agent"),
        ("agent_registered", "hya/multi-agent"),
        ("agent_activity_changed", "hya/multi-agent"),
        ("resident_work_started", "hya/multi-agent"),
        ("resident_work_finished", "hya/multi-agent"),
        ("agent_heartbeat", "hya/multi-agent"),
        ("subagent_reported", "hya/multi-agent"),
        ("handoff_committed", "hya/multi-agent"),
        ("agent_archived", "hya/multi-agent"),
        ("agent_restarted", "hya/multi-agent"),
    ];
    for (tag, expected_bundle) in tags {
        assert_eq!(legacy_event_bundle(tag), Some(expected_bundle));
        let raw = json!({
            "type": tag,
            "session": session,
            "extra": 42
        })
        .to_string();
        let (rewritten, matched) = rewrite_event_payload(&raw, &session.storage_key())
            .unwrap()
            .expect("v1 domain event must rewrite");
        assert_eq!(matched, tag);
        let decoded: hya_native_v3_wire::domain::Event = serde_json::from_str(&rewritten).unwrap();
        match decoded {
            hya_native_v3_wire::domain::Event::Extension {
                session: got_session,
                bundle,
                kind,
                payload,
            } => {
                assert_eq!(got_session, session);
                assert_eq!(bundle, expected_bundle);
                assert_eq!(kind, tag);
                assert_eq!(payload["extra"], json!(42));
            }
            other => panic!("expected Event::Extension for `{tag}`, got {other:?}"),
        }
    }

    // Kernel events must stay untouched.
    let kernel = json!({
        "type": "session_titled",
        "session": session,
        "title": "Keep Me"
    })
    .to_string();
    assert!(
        rewrite_event_payload(&kernel, &session.storage_key())
            .unwrap()
            .is_none()
    );
}

#[test]
fn config_migration_merges_with_existing_bundle_config() {
    use hya_backend::migration::config_v1_to_v2::plan_config_migration;

    let ws = TempWorkspace::new("cfg-merge");
    let cfg_path = ws.root.join("config.yaml");
    fs::write(
        &cfg_path,
        "default_model: hya/offline\nwebsearch:\n  provider: tavily\n",
    )
    .unwrap();
    let existing_net = user_bundle_config_path(&cfg_path, "hya/network");
    fs::create_dir_all(existing_net.parent().unwrap()).unwrap();
    let original_net_yaml = "custom_key: preserve_me\n";
    fs::write(&existing_net, original_net_yaml).unwrap();

    let plan = plan_config_migration(&cfg_path).unwrap();
    assert!(plan.needs_migration);

    let merged: serde_norway::Value =
        serde_norway::from_str(&plan.bundle_config_writes[&existing_net]).unwrap();
    assert_eq!(merged["custom_key"].as_str(), Some("preserve_me"));
    assert_eq!(merged["websearch"]["provider"].as_str(), Some("tavily"));
}

#[test]
fn bare_v1_config_with_moved_kind_enables_provider_bundle() {
    use hya_backend::migration::config_v1_to_v2::plan_config_migration;

    let migrated = |name: &str, yaml: &str| {
        let ws = TempWorkspace::new(name);
        let cfg_path = ws.root.join("config.yaml");
        fs::write(&cfg_path, yaml).unwrap();
        let plan = plan_config_migration(&cfg_path).unwrap();
        let config: serde_norway::Value =
            serde_norway::from_str(plan.new_config_yaml.as_deref().unwrap()).unwrap();
        (config, plan.notes)
    };
    let enabled = |config: &serde_norway::Value| -> Vec<String> {
        config["bundles"]["builtin"]["enable"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect()
    };

    // A bare config keeps its moved providers (and model overrides) routable.
    let (config, notes) = migrated(
        "bare-moved",
        "bundles:\n  builtin:\n    profile: bare\n    enable: [hya/plan]\nproviders:\n  claude:\n    kind: anthropic\n    base_url: https://api.anthropic.com/v1\n    models: [claude-sonnet-4-6]\n  gw:\n    kind: openai\n    base_url: https://gw.example/v1\n    models:\n      - gpt-5\n      - id: codex\n        kind: openai-codex\n",
    );
    assert_eq!(
        enabled(&config),
        ["hya/plan", "hya/openai-oauth", "hya/provider-anthropic"]
    );
    assert_eq!(
        config["providers"]["gw"]["models"][1]["kind"].as_str(),
        Some("openai-chatgpt")
    );
    assert_eq!(
        config["providers"]["gw"]["base_url"].as_str(),
        Some("https://gw.example/v1")
    );
    assert!(notes.iter().any(|note| note.contains("hya/openai-oauth")));

    let (config, _) = migrated(
        "retired-model-route",
        r#"
providers:
  mixed:
    kind: openai-response
    base_url: https://chatgpt.com/backend-api/codex
    models: [{id: codex, kind: openai-codex}]
  already-chatgpt:
    kind: openai-chatgpt
    base_url: https://chatgpt.com/backend-api/another-route
    models: [gpt-5]
"#,
    );
    let mixed = &config["providers"]["mixed"];
    assert_eq!(mixed["kind"].as_str(), Some("openai-response"));
    assert_eq!(mixed["models"][0]["kind"].as_str(), Some("openai-chatgpt"));
    for id in ["mixed", "already-chatgpt"] {
        assert_eq!(
            config["providers"][id]["base_url"].as_str(),
            Some("https://api.openai.com/v1")
        );
    }

    // Full configs already enable every provider bundle; bare configs on core kinds need none.
    let (config, _) = migrated(
        "full-moved",
        "providers:\n  claude:\n    kind: anthropic\n    base_url: https://x/v1\n    models: [m]\n",
    );
    assert_eq!(
        config["bundles"]["builtin"]["profile"].as_str(),
        Some("full")
    );
    assert!(enabled(&config).is_empty());
    let (config, _) = migrated(
        "bare-core",
        "bundles:\n  builtin:\n    profile: bare\nproviders:\n  gw:\n    kind: openai\n    base_url: https://x/v1\n    models: [m]\n",
    );
    assert!(config["bundles"]["builtin"].get("enable").is_none());
}

#[test]
fn existing_v2_bare_config_with_moved_kind_and_stored_oauth_upgrades_and_rolls_back() {
    use hya_backend::migration::backup::{
        ArtifactKind, BackupTarget, create_backup_snapshot, rollback_from_backup,
    };
    use hya_backend::migration::config_v1_to_v2::{
        ConfigCheckStatus, check_config, plan_config_migration,
    };

    let ws = TempWorkspace::new("v2-bare-upgrade");
    let cfg_path = ws.root.join("config.yaml");
    let original_yaml = "\
schema_version: 2
bundles:
  builtin:
    profile: bare
    enable:
      - hya/plan
    disable: []
providers:
  claude:
    kind: anthropic
    base_url: https://api.anthropic.com/v1
    models:
      - claude-sonnet-4-6
  gw:
    kind: openai
    base_url: https://gw.example/v1
    models:
      - gpt-5
";
    fs::write(&cfg_path, original_yaml).unwrap();

    // The retired OAuth type also needs the replacement bundle when the
    // provider uses a gateway kind.
    let auth_dir = ws.root.join("auth");
    fs::create_dir_all(&auth_dir).unwrap();
    fs::write(
        auth_dir.join("gw.yml"),
        "type: oauth\noauth_type: openai-codex\naccess_token: a\nrefresh_token: r\nexpires_at: 2030-01-01T00:00:00Z\n",
    ).unwrap();
    fs::write(
        auth_dir.join("grok.yaml"),
        "type: oauth\noauth_type: grok-build\naccess_token: a\nrefresh_token: r\nexpires_at: 2030-01-01T00:00:00Z\n",
    )
    .unwrap();

    let pre_sha = file_sha256(&cfg_path).unwrap().0;

    // `check_config` must detect the needed provider bundles even though `schema_version` is already 2.
    let report = check_config(&cfg_path).unwrap();
    assert_eq!(report.status, ConfigCheckStatus::NeedsMigration);
    assert_eq!(report.schema_version, Some(2));
    assert!(
        report
            .reasons
            .iter()
            .any(|r| r.contains("hya/provider-anthropic")),
        "{:?}",
        report.reasons
    );
    assert!(
        report
            .reasons
            .iter()
            .any(|r| r.contains("hya/openai-oauth")),
        "{:?}",
        report.reasons
    );
    assert!(
        report
            .reasons
            .iter()
            .any(|r| r.contains("hya/provider-grok")),
        "{:?}",
        report.reasons
    );

    // `plan_config_migration` + SHA-256 backup + the planned rewrite.
    let plan = plan_config_migration(&cfg_path).unwrap();
    assert!(plan.needs_migration);
    assert!(plan.bundle_config_writes.is_empty());
    let backup_dir = ws.root.join("backup");
    let target = BackupTarget {
        path: cfg_path.clone(),
        kind: ArtifactKind::ConfigYaml,
    };
    create_backup_snapshot(&backup_dir, &[target]).unwrap();
    fs::write(&cfg_path, plan.new_config_yaml.as_deref().unwrap()).unwrap();

    let upgraded: serde_norway::Value =
        serde_norway::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(upgraded["schema_version"].as_u64(), Some(2));
    assert_eq!(upgraded["providers"]["gw"]["kind"].as_str(), Some("openai"));
    assert_eq!(
        upgraded["providers"]["gw"]["base_url"].as_str(),
        Some("https://gw.example/v1")
    );
    assert!(
        plan.notes
            .iter()
            .any(|note| note.contains("hya auth login <provider> --oauth chatgpt-plan"))
    );
    let enabled: Vec<&str> = upgraded["bundles"]["builtin"]["enable"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        enabled,
        [
            "hya/plan",
            "hya/provider-anthropic",
            "hya/openai-oauth",
            "hya/provider-grok",
        ]
    );

    // Re-running `check_config` after upgrade must report AlreadyV2 (idempotent).
    let after = check_config(&cfg_path).unwrap();
    assert_eq!(after.status, ConfigCheckStatus::AlreadyV2);
    assert!(after.reasons.is_empty(), "{:?}", after.reasons);

    // Rollback restores the exact byte-identical original v2 `config.yaml`.
    rollback_from_backup(&backup_dir).unwrap();
    assert_eq!(file_sha256(&cfg_path).unwrap().0, pre_sha);
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), original_yaml);
}

#[test]
fn tui_v1_binary_layout_upgrades_to_v4_with_dynamic_extension_panes() {
    use hya_backend::migration::tui_v1_to_v2::migrate_pane_layout_value;

    let mut v1_layout = json!({
        "version": 1,
        "active": "pane-1",
        "root": {
            "type": "split",
            "axis": "vertical",
            "weight": 0.7,
            "first": { "type": "pane", "id": "pane-1", "kind": "conversation" },
            "second": { "type": "pane", "id": "pane-2", "kind": "workflows" }
        }
    });
    let mut changes = Vec::new();
    let changed =
        migrate_pane_layout_value(&mut v1_layout, Path::new("tui.json"), &mut changes).unwrap();
    assert!(changed);
    assert_eq!(v1_layout["version"], json!(4));
    let dumped = serde_json::to_string(&v1_layout).unwrap();
    assert!(dumped.contains(PANEL_WORKFLOWS));
    assert!(dumped.contains("\"kind\":\"composer\""));
    assert!(dumped.contains("\"kind\":\"projects\""));
}

#[tokio::test]
async fn v2_to_v3_cli_roundtrip() {
    let ws = TempWorkspace::new("v2-roundtrip");
    let original = [
        (
            "config/config.yaml",
            r#"schema_version: 2
default_model: openai/gpt-test
default_agent: build
reasoning: medium
providers:
  openai:
    kind: openai
    base_url: https://api.openai.com/v1
    api_key: '${TEST_PROVIDER_KEY}'
    headers: {X-Test: sample}
    prompt_cache: false
    retry: {max_attempts: 2}
    models:
      - gpt-test
      - {id: gpt-other, name: Other}
mcp:
  example: {command: [example-mcp], enabled: false}
plugins:
  sample: {command: [example-plugin], enabled: false, config: {limit: 42}}
permission:
  model: danger
  rules:
    - {target: command, selector: '^git status$', permission: allow}
    - {target: tool, selector: '^write$', permission: ask}
    - {target: mcp, selector: '^mcp__docs__', permission: deny}
categories: {coding: [openai/gpt-test]}
roles: {fast: openai/gpt-other}
agents:
  build: {model: openai/gpt-test}
bundles:
  builtin: {profile: full}
"#,
        ),
        (
            "config/bundles/hya%2Fnetwork/config.yml",
            "websearch: {enabled: false, api_key: {env:TEST_SEARCH_KEY}}\n",
        ),
        (
            "config/bundles/hya%2Fcompaction/config.yml",
            "compaction: {keep_recent: 12}\nagents:\n  build: {reasoning: high}\n",
        ),
        ("config/auth/openai.yaml", "token: sample-api-key\n"),
        (
            "config/auth/anthropic.yml",
            "type: oauth\noauth_type: anthropic\naccess_token: sample-access\nrefresh_token: sample-refresh\nexpires_at: 2030-01-01T00:00:00Z\naccount_id: sample-account\nid_token: sample-id\n",
        ),
        ("config/tui.toml", "version = 1\ntheme = \"light\"\n"),
        (
            "config/tui.json",
            r#"{"theme":"ember","vim":true,"notifications":false,"permissionMode":"strict","keybindings":{"ctrl+k":{"command":"/config","scope":"workspace"},"ctrl+j":null},"paneLayout":{"version":4,"root":{"type":"pane","kind":"conversation","id":1}},"seenNotices":["one"],"extensionEnabled":{"hya/network":false},"extensionTrusted":{"hya/network":true},"extensionSandbox":"required"}"#,
        ),
        ("cache/model_cache.db", "legacy cache page"),
        ("cache/model_cache.db-wal", "legacy cache WAL"),
        ("cache/model_cache.db-shm", "legacy cache SHM"),
    ];
    let created = [
        "config/config.toml",
        "config/permissions.toml",
        "config/models.toml",
        "data/auth.json",
        "state/tui-state.json",
    ];
    for (relative, data) in original {
        let path = ws.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        #[cfg(unix)]
        if relative.starts_with("config/auth/") {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
    }

    let db = ws.root.join("state/sessions.db");
    fs::create_dir(db.parent().unwrap()).unwrap();
    let repo = ws.root.join("repo");
    let second_root = ws.root.join("repo-two");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&second_root).unwrap();
    let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
    let project = store
        .create_project(
            "test",
            &[
                repo.display().to_string(),
                second_root.display().to_string(),
            ],
        )
        .await
        .unwrap();
    for (id, scope, action, resource) in [
        ("global", "global".to_owned(), "websearch", "offline*"),
        ("empty-scope", String::new(), "mcp", "notes:list"),
        ("project", project.id.to_string(), "write", "notes/*.md"),
        ("malformed", project.id.to_string(), "tool", ""),
    ] {
        store
            .save_permission(&hya_store::SavedPermission {
                id: id.into(),
                project_id: scope,
                action: action.into(),
                resource: resource.into(),
                time_created_ms: None,
            })
            .await
            .unwrap();
    }
    store
        .drain_for_exit(std::time::Duration::from_secs(2))
        .await;
    drop(store);
    let db_before = fs::read(&db).unwrap();

    let command = |program: &Path| {
        let mut command = Command::new(program);
        command
            .current_dir(&ws.root)
            .env("HYA_HOME", &ws.root)
            .env("TEST_SEARCH_KEY", "sample-search-key");
        for variable in [
            "HYA_CONFIG",
            "HYA_MODELS_CONFIG",
            "HYA_TUI_TOML",
            "HYA_TUI_CONFIG",
            "HYA_TUI_STATE",
            "HYA_PROFILE",
        ] {
            command.env_remove(variable);
        }
        command
    };
    let backup = ws.root.join("backup");
    let migration_bin = migration_bin(&ws.root);
    let run = |args: &[&str], success: bool| {
        let output = command(&migration_bin)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), success, "{stderr}");
        assert!(!stderr.contains("sample-api-key"));
        if success {
            serde_json::from_slice(&output.stdout).unwrap()
        } else {
            JsonValue::Null
        }
    };
    assert_eq!(run(&["check"], true)["needs_migration"], true);
    assert_eq!(
        run(&["run", "--dry-run", "--backup-dir", "backup"], true)["dry_run"],
        true
    );
    assert!(!backup.exists());
    assert_eq!(fs::read(&db).unwrap(), db_before);
    for (path, data) in original {
        assert_eq!(fs::read(ws.root.join(path)).unwrap(), data.as_bytes());
    }
    for path in created {
        assert!(!ws.root.join(path).exists());
    }

    assert_eq!(
        run(&["run", "--backup-dir", "backup"], true)["config"]["migrated"],
        true
    );
    let permissions = ws.root.join("config/permissions.toml");
    let file = hya_backend::app::config::PermissionsStore::open(permissions.clone())
        .unwrap()
        .snapshot();
    assert_eq!(file.default_mode.as_str(), "bypass");
    assert_eq!(
        file.allow,
        [
            "Bash(re:^git status$)",
            "mcp__notes__list",
            "WebSearch(offline*)"
        ]
    );
    assert_eq!(file.ask, ["Tool(write)"]);
    assert_eq!(file.deny, ["mcp__docs__*"]);
    assert_eq!(file.projects.len(), 2);
    for root in [repo, second_root] {
        let root = root.canonicalize().unwrap();
        let project = &file.projects[root.to_str().unwrap()];
        assert!(project.trust.is_none());
        assert_eq!(project.allow, ["Write(notes/*.md)"]);
        let spec = hya_backend::app::config::effective_permission_spec(&file, None, &[root], None)
            .unwrap();
        assert!(spec.allow.contains(&"Write(notes/*.md)".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(permissions).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let check = run(&["check"], true);
    assert_eq!(check["needs_migration"], false);
    assert_eq!(check["config"]["status"], "up_to_date");
    assert!(run(&["run"], true).get("backup_dir").is_none());
    for (path, _) in original {
        if path != "config/tui.toml" {
            assert!(!ws.root.join(path).exists(), "{path}");
        }
    }
    assert!(!ws.root.join("config/auth").exists());
    assert!(!ws.root.join("config/bundles").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(ws.root.join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(ws.root.join("data/auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Start the runtime-loader assertions in a separate process with the fixture's HYA_HOME.
    let output = command(&std::env::current_exe().unwrap())
        .args([
            "--exact",
            "migration::verify_migrated_v2_loaders",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let manifest = verify_backup_manifest(&backup).unwrap();
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.original_path.ends_with("auth/openai.yaml"))
        .unwrap();
    let snapshot = backup.join(entry.backup_rel_path.as_ref().unwrap());
    let bytes = fs::read(&snapshot).unwrap();
    let mut tampered = bytes.clone();
    tampered[0] ^= 1;
    fs::write(&snapshot, tampered).unwrap();
    let live: Vec<_> = created.iter().map(|path| ws.root.join(path)).collect();
    let live_refs: Vec<_> = live.iter().map(PathBuf::as_path).collect();
    let before = snapshot_hashes(&live_refs);
    run(&["rollback", "--backup", "backup"], false);
    assert_eq!(snapshot_hashes(&live_refs), before);
    assert!(!ws.root.join("config/config.yaml").exists());

    fs::write(snapshot, bytes).unwrap();
    run(&["rollback", "--backup", "backup"], true);
    for (path, data) in original {
        let restored = ws.root.join(path);
        assert_eq!(
            file_sha256(&restored).unwrap().0,
            sha256_hex(data.as_bytes())
        );
        assert_eq!(fs::read(&restored).unwrap(), data.as_bytes());
        #[cfg(unix)]
        if path.starts_with("config/auth/") {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&restored).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
    }
    for path in live {
        assert!(!path.exists());
    }
    assert_eq!(fs::read(&db).unwrap(), db_before);
}

#[test]
#[ignore = "run by v2_to_v3_cli_roundtrip with an isolated HYA_HOME"]
fn verify_migrated_v2_loaders() {
    use hya_backend::app::{auth, config};

    let path = config::active_config_path();
    let report = config::load_effective_config(&path, &[]).unwrap();
    assert!(config::parse().unwrap().is_some());
    let table = &report.table;
    assert_eq!(table["default_model"].as_str(), Some("openai/gpt-test"));
    assert_eq!(table["default_agent"].as_str(), Some("build"));
    assert_eq!(table["reasoning"].as_str(), Some("medium"));
    assert_eq!(
        table["agents"]["build"]["model"].as_str(),
        Some("openai/gpt-test")
    );
    assert_eq!(table["agents"]["build"]["reasoning"].as_str(), Some("high"));
    assert_eq!(
        table["mcp"]["example"]["command"].as_array().unwrap()[0].as_str(),
        Some("example-mcp")
    );
    assert_eq!(
        table["plugins"]["sample"]["config"]["limit"].as_integer(),
        Some(42)
    );
    config::validate_base_config(&path).unwrap();
    assert!(!table.contains_key("permission"));
    assert_eq!(
        table["categories"]["coding"].as_array().unwrap()[0].as_str(),
        Some("openai/gpt-test")
    );
    assert_eq!(table["roles"]["fast"].as_str(), Some("openai/gpt-other"));
    assert!(!table.contains_key("providers"));
    assert_eq!(
        table["bundles"]["hya/network"]["websearch"]["api_key"].as_str(),
        Some("{env:TEST_SEARCH_KEY}")
    );
    assert_eq!(
        report.settings.bundle_config_json("hya/network")["websearch"],
        json!({"enabled":false,"api_key":"sample-search-key"})
    );
    assert_eq!(
        report.settings.bundle_config_json("hya/compaction")["compaction"]["keep_recent"],
        12
    );

    let providers = config::provider_declarations().unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].id, "openai");
    assert_eq!(providers[0].kind, "openai");
    assert_eq!(providers[0].base_url, "https://api.openai.com/v1");
    assert!(providers[0].inline_api_key);
    let models_path = config::models_path_from_report(&path, &report);
    config::validate_models_file(&models_path).unwrap();
    let models: toml::Table = toml::from_str(&fs::read_to_string(models_path).unwrap()).unwrap();
    let openai = &models["providers"]["openai"];
    assert_eq!(openai["api_key"].as_str(), Some("{env:TEST_PROVIDER_KEY}"));
    assert_eq!(openai["headers"]["X-Test"].as_str(), Some("sample"));
    assert_eq!(openai["retry"]["max_attempts"].as_integer(), Some(2));
    assert_eq!(openai["prompt_cache"].as_bool(), Some(false));
    let entries = openai["models"].as_array().unwrap();
    assert_eq!(entries[0].as_str(), Some("gpt-test"));
    assert_eq!(entries[1]["id"].as_str(), Some("gpt-other"));

    assert_eq!(
        auth::load_token("openai").unwrap().as_deref(),
        Some("sample-api-key")
    );
    let oauth = auth::load_credential("anthropic").unwrap().unwrap();
    let oauth = oauth.oauth().unwrap();
    assert_eq!(oauth.oauth_type, "anthropic");
    assert_eq!(oauth.access_token, "sample-access");
    assert_eq!(oauth.refresh_token, "sample-refresh");
    assert_eq!(oauth.expires_at, "2030-01-01T00:00:00Z");
    assert_eq!(oauth.account_id.as_deref(), Some("sample-account"));
    assert_eq!(oauth.id_token.as_deref(), Some("sample-id"));

    let tui: toml::Table =
        toml::from_str(&fs::read_to_string(path.with_file_name("tui.toml")).unwrap()).unwrap();
    assert_eq!(tui["version"].as_integer(), Some(2));
    assert_eq!(tui["theme"].as_str(), Some("light"));
    assert_eq!(tui["vim"].as_bool(), Some(true));
    assert_eq!(tui["notifications"].as_bool(), Some(false));
    assert_eq!(tui["permission_mode"].as_str(), Some("strict"));
    assert_eq!(tui["keys"]["ctrl+k"]["command"].as_str(), Some("/config"));
    let state: JsonValue = serde_json::from_slice(
        &fs::read(
            hya_version::paths::state_dir()
                .unwrap()
                .join("tui-state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(state["paneLayout"]["version"], 4);
    assert_eq!(state["seenNotices"], json!(["one"]));
    assert_eq!(state["extensionEnabled"]["hya/network"], false);
    assert_eq!(state["extensionTrusted"]["hya/network"], true);
    assert_eq!(state["extensionSandbox"], "required");
    assert_eq!(state["keybindings"]["ctrl+k"]["scope"], "workspace");
    assert!(
        state["keybindings"]
            .as_object()
            .unwrap()
            .contains_key("ctrl+j")
    );
    assert!(state["keybindings"]["ctrl+j"].is_null());
    assert!(state.get("theme").is_none());
}

#[tokio::test]
async fn migration_merges_existing_destinations_and_restores_them_exactly() {
    use hya_backend::app::auth::{CredentialStore as _, JsonFileCredentialStore};

    let ws = TempWorkspace::new("v3-merge");
    let targets = MigrationTargets {
        db: ws.root.join("sessions.db"),
        config: ws.root.join("config.yaml"),
        tui_toml: ws.root.join("tui.toml"),
        tui_json: ws.root.join("tui.json"),
        registry: ws.root.join("registry.sqlite3"),
        bundles_dirs: Vec::new(),
        auth_dir: ws.root.join("auth"),
        auth_json: ws.root.join("data/auth.json"),
        tui_state: ws.root.join("state/tui-state.json"),
        model_cache_db: ws.root.join("model_cache.db"),
    };
    let config_toml = targets.config.with_extension("toml");
    let models = targets.config.with_file_name("models.toml");
    let permissions = targets.config.with_file_name("permissions.toml");
    let repo = ws.root.canonicalize().unwrap();
    let policy = format!(
        "schema_version = 1\n# Keep original bytes on rollback\ndefault_mode = 'strict'\ndeny = ['Bash(re:^git push$)']\n[projects.{}]\ntrust = 'limited'\n",
        toml::Value::String(repo.display().to_string())
    );
    let existing = [
        (&permissions, policy.as_str()),
        (
            &config_toml,
            "schema_version = 3\ndefault_agent = \"preserved\"\n",
        ),
        (
            &models,
            "schema_version = 1\n# preserve this declaration\n[providers.openai]\nmodels = [\"existing\"]\n",
        ),
        (
            &targets.auth_json,
            "{\"openai\":{\"type\":\"api\",\"token\":\"existing\"}}\n",
        ),
        (&targets.tui_state, "{\"seenNotices\":[\"existing\"]}\n"),
    ];
    for (path, data) in existing {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&permissions, fs::Permissions::from_mode(0o640)).unwrap();
    }
    fs::write(
        &targets.config,
        r#"schema_version: 2
default_agent: legacy
providers:
  openai: {models: [legacy]}
  chatgpt: {kind: openai-codex, base_url: 'https://chatgpt.com/backend-api/codex', models: [gpt-5]}
permission:
  mode: yolo
  rules:
    - {target: command, selector: '^git push$', permission: allow}
    - {target: tool, selector: '^read$', permission: allow}
"#,
    )
    .unwrap();
    fs::create_dir(&targets.auth_dir).unwrap();
    fs::write(targets.auth_dir.join("openai.yaml"), "token: legacy\n").unwrap();
    fs::write(targets.auth_dir.join("anthropic.yaml"), "token: added\n").unwrap();
    let old_auth = targets.auth_dir.join("chatgpt.yaml");
    let old_tokens = "type: oauth\noauth_type: openai-codex\naccess_token: retired-access\nrefresh_token: retired-refresh\nexpires_at: 2030-01-01T00:00:00Z\n";
    fs::write(&old_auth, old_tokens).unwrap();
    fs::write(
        &targets.tui_json,
        r#"{"seenNotices":["legacy"],"extensionEnabled":{"hya/network":true}}"#,
    )
    .unwrap();

    let backup = ws.root.join("first-backup");
    let report = run_migration(
        &targets,
        &RunOptions {
            dry_run: false,
            backup_dir: Some(backup.clone()),
        },
    )
    .await
    .unwrap();
    assert!(report.v3_files.iter().any(|f| f.path == models));
    let migrated_models: toml::Value =
        toml::from_str(&fs::read_to_string(&models).unwrap()).unwrap();
    assert_eq!(
        migrated_models["providers"]["openai"]["models"]
            .as_array()
            .unwrap()[0]
            .as_str(),
        Some("existing")
    );
    assert_eq!(
        migrated_models["providers"]["chatgpt"]["kind"].as_str(),
        Some("openai-chatgpt")
    );
    assert_eq!(
        migrated_models["providers"]["chatgpt"]["base_url"].as_str(),
        Some("https://api.openai.com/v1")
    );
    let config = hya_backend::app::config::load_effective_config(&config_toml, &[]).unwrap();
    assert_eq!(config.table["default_agent"].as_str(), Some("preserved"));
    assert!(
        config.table["bundles"]["builtin"]["enable"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id.as_str() == Some("hya/openai-oauth"))
    );
    assert!(
        report
            .config
            .notes
            .iter()
            .any(|note| note.contains("Retired OAuth credentials")
                && note.contains("hya auth login chatgpt --oauth chatgpt-plan"))
    );
    let file = hya_backend::app::config::PermissionsStore::open(permissions.clone())
        .unwrap()
        .snapshot();
    assert_eq!(file.default_mode.as_str(), "strict");
    assert_eq!(
        file.projects[repo.to_str().unwrap()].trust,
        Some(hya_backend::app::config::ProjectTrust::Limited)
    );
    assert_eq!(file.deny, ["Bash(re:^git push$)"]);
    assert_eq!(file.allow, ["Tool(read)", "Bash(re:^git push$)"]);
    assert!(!old_auth.exists());
    let auth = JsonFileCredentialStore::new(targets.auth_json.clone());
    assert_eq!(auth.load("chatgpt").unwrap(), None);
    assert_eq!(
        auth.load("openai").unwrap().unwrap().access_token(),
        "existing"
    );
    assert_eq!(
        auth.load("anthropic").unwrap().unwrap().access_token(),
        "added"
    );
    let state: JsonValue = serde_json::from_slice(&fs::read(&targets.tui_state).unwrap()).unwrap();
    assert_eq!(state["seenNotices"], json!(["existing"]));
    assert_eq!(state["extensionEnabled"]["hya/network"], true);
    rollback(&backup).unwrap();
    assert_eq!(fs::read_to_string(old_auth).unwrap(), old_tokens);
    for (path, data) in existing {
        assert_eq!(fs::read_to_string(path).unwrap(), data);
    }
    assert!(!targets.tui_toml.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&permissions).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    // Config is written first. Model validation fails later, after both atomic replacements.
    let legacy =
        "schema_version: 2\nproviders:\n  broken: {kind: openai, base_url: invalid-secret-value}\n";
    fs::write(&targets.config, legacy).unwrap();
    let error = run_migration(
        &targets,
        &RunOptions {
            dry_run: false,
            backup_dir: Some(ws.root.join("failed-backup")),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MigrationError::InvalidArtifact { ref path, .. } if path == &models));
    assert!(!error.to_string().contains("invalid-secret-value"));
    for (path, data) in existing {
        assert_eq!(fs::read_to_string(path).unwrap(), data);
    }
    assert_eq!(fs::read_to_string(&targets.config).unwrap(), legacy);
    assert_eq!(
        fs::read_to_string(targets.auth_dir.join("openai.yaml")).unwrap(),
        "token: legacy\n"
    );
    assert!(targets.tui_json.exists());
    assert!(!targets.tui_toml.exists());
}
