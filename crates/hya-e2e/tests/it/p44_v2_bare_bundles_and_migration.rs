//! Track P v2 E2E matrix scenarios (ADR-0039):
//! - `T1.26`: `hya/agent-channels` disabled: no `channel://` scheme, mail tools,
//!   or BundleApi, while the rest of the full set stays active; a multi-agent
//!   worker's answer still reaches the lead.
//! - `T1.27`: Composition matrix: bare, each first-party bundle alone plus
//!   its declared prerequisites, cross pairs, and full; each cell checks that
//!   only the enabled bundles' tools, native services and hooks, BundleApis,
//!   and agents exist, and that the default agent follows the set.
//! - `T2.56`: Pure `hya --bare` (`exec` and `serve`) from an isolated prefix with
//!   zero `bundles/builtin/` present on disk.
//! - `T2.57`: Selective `bundles.builtin.disable` matrix (`hya/hashline` falling back
//!   to standard `read`/`write`/`edit`/`grep`, `hya/network` air-gapped, and
//!   `hya/multi-agent` hiding `agent()` in Core Code Mode and multi-agent tools,
//!   and `hya/session-title` leaving sessions untitled).
//! - `T2.58`: Standalone `hya-migration` CLI E2E (`check` -> `run` -> v2 `hya`
//!   replay -> SHA-256 verified `rollback`).
//! - `T2.59`: `--bare serve` and `--bare exec` start no native service and
//!   offer none of the multi-agent tools; the full set starts
//!   `hya/multi-agent`'s service.
//! - `T2.60`: `--bare serve` and `--bare exec` start exactly the kernel
//!   service set (`service` startup marks) and no native service; the full
//!   set starts a superset.
//! - `T2.63`: Bare plus one provider bundle against fake wire streams: each
//!   moved kind answers a tool turn and a text turn, a stored 0.51 Codex OAuth
//!   credential authenticates, and a disabled provider bundle leaves its
//!   provider unsupported while an `openai` provider still answers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use hya_api::v2 as pb;
use hya_e2e::{
    E2eEnvBuilder, default_backend_bin, default_migration_bin, text_step, tool_step,
    unique_temp_dir,
};
use hya_proto::{FinishReason, MessageId, OwnerRunId, PartId, Role, SessionId};
use serde_json::{Value, json};
use sqlx::Connection as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

struct TempCleanup(std::path::PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn offered_tool_names(req: &Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

fn offered_tool_description(req: &Value, name: &str) -> Option<String> {
    req["tools"]
        .as_array()?
        .iter()
        .find(|t| t["function"]["name"].as_str() == Some(name))
        .and_then(|t| t["function"]["description"].as_str())
        .map(str::to_owned)
}

fn all_requests_json(reqs: &[Value], start: usize) -> String {
    reqs[start..]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tool error a `read channel://…` gets when no bundle registers the scheme.
const UNKNOWN_CHANNEL_SCHEME: &str = "unknown handle scheme: channel://";

/// T2.56 — Pure `hya --bare` (`exec` and `serve`) runs cleanly from an isolated
/// `<prefix>/bin/hya` directory with zero `bundles/builtin/` present on disk.
#[tokio::test]
async fn pure_hya_bare_exec_and_serve_without_builtin_bundles() {
    let scratch = TempCleanup(unique_temp_dir("hya-e2e-pure-bare").unwrap());
    let isolated_bin_dir = scratch.0.join("isolated-prefix/bin");
    let empty_bundles = scratch.0.join("empty-bundles");
    std::fs::create_dir_all(&isolated_bin_dir).unwrap();
    std::fs::create_dir_all(&empty_bundles).unwrap();
    let isolated_hya = isolated_bin_dir.join("hya");
    std::fs::copy(default_backend_bin(), &isolated_hya).unwrap();
    assert!(
        !scratch.0.join("isolated-prefix/bundles").exists(),
        "isolated bare prefix must have zero bundles/"
    );

    // 1. Pure `hya --bare exec` exercising standard `write`/`read`/`edit`/`grep`/`todo`.
    let headless = E2eEnvBuilder::new()
        .binary(isolated_hya.clone())
        .scripts(vec![
            tool_step(
                "write",
                json!({"path": "bare_notes.txt", "content": "alpha\nbeta\ngamma\n"}),
            ),
            tool_step("read", json!({"path": "bare_notes.txt"})),
            tool_step(
                "edit",
                json!({"path": "bare_notes.txt", "old": "beta", "new": "BARE_EDITED"}),
            ),
            tool_step(
                "grep",
                json!({"pattern": "BARE_EDITED", "path": "bare_notes.txt"}),
            ),
            tool_step(
                "todo",
                json!({"ops": [{"op": "add", "content": "Bare kernel task"}]}),
            ),
            tool_step("read", json!({"path": "channel://main?last=5"})),
            text_step("PURE_BARE_EXEC_OK"),
        ])
        .build_headless()
        .await
        .expect("headless bare env");

    let bare_db = headless.root.join("pure-bare-exec.db");
    let mut exec_cmd = headless.command();
    exec_cmd
        .env("HYA_FIRST_PARTY_SOURCE_ROOT", &empty_bundles)
        .args(["--bare", "--model", "fake/model", "--yolo", "--db"])
        .arg(&bare_db)
        .args(["exec", "--json", "exercise pure bare primitives"]);
    let exec_out = tokio::time::timeout(Duration::from_secs(30), exec_cmd.output())
        .await
        .expect("pure bare exec timed out")
        .expect("spawn pure bare exec");
    assert!(
        exec_out.status.success(),
        "pure bare exec failed: stderr={}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    let exec_stdout = String::from_utf8_lossy(&exec_out.stdout);
    assert!(
        exec_stdout.contains("PURE_BARE_EXEC_OK"),
        "missing final text in bare exec JSONL: {exec_stdout}"
    );
    let edited_disk = std::fs::read_to_string(headless.project.join("bare_notes.txt")).unwrap();
    assert_eq!(edited_disk, "alpha\nBARE_EDITED\ngamma\n");

    let exec_reqs = headless.fake.requests().unwrap();
    // Bare loads no `hya/session-title`, so no session is titled.
    assert!(headless.fake.title_requests().unwrap().is_empty());
    assert!(!exec_reqs.is_empty());
    let exec_tools = offered_tool_names(&exec_reqs[0]);
    for core_tool in ["read", "write", "edit", "bash", "grep", "todo", "rewrite"] {
        assert!(
            exec_tools.iter().any(|t| t == core_tool),
            "pure bare exec missing core tool `{core_tool}`: {exec_tools:?}"
        );
    }
    for bundle_tool in [
        "webfetch",
        "websearch",
        "task",
        "list_agents",
        "send",
        "list_channel",
        "ls",
        "glob",
        "find",
        "workflow",
        "plan_exit",
    ] {
        assert!(
            !exec_tools.iter().any(|t| t == bundle_tool),
            "pure bare exec must not expose bundle tool `{bundle_tool}`: {exec_tools:?}"
        );
    }
    let exec_dump = all_requests_json(&exec_reqs, 1);
    assert!(
        exec_dump.contains("BARE_EDITED") && exec_dump.contains("Bare kernel task"),
        "expected bare grep and todo results in follow-up requests: {exec_dump}"
    );
    assert!(
        exec_dump.contains(UNKNOWN_CHANNEL_SCHEME),
        "bare has no `channel://` scheme: {exec_dump}"
    );

    // `hya workflow` is contributed by `hya/workflow`, so bare has no such command.
    let mut workflow_cmd = headless.command();
    workflow_cmd
        .env("HYA_FIRST_PARTY_SOURCE_ROOT", &empty_bundles)
        .args(["--bare", "workflow", "list"]);
    let workflow_out = tokio::time::timeout(Duration::from_secs(30), workflow_cmd.output())
        .await
        .expect("bare workflow list timed out")
        .expect("spawn bare workflow list");
    assert!(
        workflow_out.status.code() == Some(2)
            && String::from_utf8_lossy(&workflow_out.stderr)
                .contains("unrecognized subcommand 'workflow'"),
        "bare workflow list must be an unknown command: status={:?} stderr={}",
        workflow_out.status,
        String::from_utf8_lossy(&workflow_out.stderr)
    );

    // 2. Pure `hya --bare serve` with zero `bundles/builtin/` present.
    let serve_env = E2eEnvBuilder::new()
        .binary(isolated_hya)
        .bare(true)
        .agent("hya-bare")
        .backend_env(
            "HYA_FIRST_PARTY_SOURCE_ROOT",
            empty_bundles.display().to_string(),
        )
        .project_file("serve_bare.txt", b"first\nSERVE_BARE_NEEDLE\n".to_vec())
        .scripts(vec![
            tool_step("read", json!({"path": "serve_bare.txt"})),
            tool_step("grep", json!({"pattern": "SERVE_BARE_NEEDLE"})),
            tool_step("read", json!({"path": "channel://main?last=5"})),
            text_step("PURE_BARE_SERVE_OK"),
        ])
        .build()
        .await
        .expect("pure bare serve env");

    let session = serve_env.create_session().await.unwrap();
    let turn = serve_env
        .prompt(session, "inspect serve_bare.txt in bare server")
        .await
        .unwrap();
    assert!(
        turn.error_message.is_empty(),
        "bare serve turn error: {}",
        turn.error_message
    );
    assert_eq!(turn.state, pb::TurnState::Finished as i32);

    let serve_reqs = serve_env.fake.requests().unwrap();
    assert!(serve_env.fake.title_requests().unwrap().is_empty());
    let serve_tools = offered_tool_names(&serve_reqs[0]);
    for core_tool in ["read", "write", "edit", "bash", "grep", "todo", "rewrite"] {
        assert!(
            serve_tools.iter().any(|t| t == core_tool),
            "pure bare serve missing core tool `{core_tool}`: {serve_tools:?}"
        );
    }
    for bundle_tool in [
        "webfetch",
        "task",
        "ls",
        "workflow",
        "send",
        "list_channel",
        "plan_exit",
    ] {
        assert!(
            !serve_tools.iter().any(|t| t == bundle_tool),
            "pure bare serve must not expose bundle tool `{bundle_tool}`: {serve_tools:?}"
        );
    }
    assert!(
        all_requests_json(&serve_reqs, 1).contains(UNKNOWN_CHANNEL_SCHEME),
        "bare serve has no `channel://` scheme"
    );
    let agents = serve_env.list_agents().await.unwrap();
    let agents_str = agents.to_string();
    assert!(
        agents_str.contains("hya-bare") && !agents_str.contains("hya-task"),
        "bare serve agents should only include hya-bare: {agents_str}"
    );
    let events = serve_env.events(session, None).await.unwrap();
    assert!(
        events.iter().any(|e| serde_json::to_string(e)
            .unwrap()
            .contains("PURE_BARE_SERVE_OK")),
        "bare serve events missing reply"
    );
}

/// T2.57 — Selective built-in bundle disable:
/// 1. `bundles.builtin.disable: [hya/hashline]` falls back cleanly to standard
///    `read`/`write`/`edit`/`grep` while keeping other bundles active.
/// 2. `bundles.builtin.disable: [hya/network]` removes `webfetch`/`websearch`
///    for air-gapped operation.
/// 3. `bundles.builtin.disable: [hya/multi-agent]` removes multi-agent tools and
///    hides/blocks `agent()` / `agents` inside Core Code Mode.
#[tokio::test]
async fn selective_builtin_bundle_disable_matrix() {
    // --- A: disable hya/hashline -> standard bare read/write/edit/grep ---
    {
        let env = E2eEnvBuilder::new()
            .disable_builtin_bundle("hya/hashline")
            .project_file("doc.txt", b"line-1\nreplace-me\nline-3\n".to_vec())
            .scripts(vec![
                tool_step("read", json!({"path": "doc.txt"})),
                tool_step(
                    "write",
                    json!({"path": "created.txt", "content": "STANDARD_WRITE_OK\n"}),
                ),
                // Standard bare `edit` schema takes `{path, old, new}` (not hashline `edits: [...]`).
                tool_step(
                    "edit",
                    json!({"path": "doc.txt", "old": "replace-me", "new": "STANDARD_EDIT_OK"}),
                ),
                tool_step(
                    "grep",
                    json!({"pattern": "STANDARD_EDIT_OK", "path": "doc.txt"}),
                ),
                text_step("HASHLINE_DISABLED_OK"),
            ])
            .build()
            .await
            .expect("disable hashline env");

        let session = env.create_session().await.unwrap();
        let turn = env
            .prompt(session, "use standard file tools without hashline")
            .await
            .unwrap();
        assert!(
            turn.error_message.is_empty(),
            "disable hashline error: {}",
            turn.error_message
        );
        assert_eq!(turn.state, pb::TurnState::Finished as i32);

        assert_eq!(
            std::fs::read_to_string(env.backend.project.join("doc.txt")).unwrap(),
            "line-1\nSTANDARD_EDIT_OK\nline-3\n"
        );
        assert_eq!(
            std::fs::read_to_string(env.backend.project.join("created.txt")).unwrap(),
            "STANDARD_WRITE_OK\n"
        );
        let reqs = env.fake.requests().unwrap();
        let tools = offered_tool_names(&reqs[0]);
        for expected in ["read", "write", "edit", "grep", "ls", "webfetch"] {
            assert!(
                tools.iter().any(|t| t == expected),
                "expected `{expected}` to remain offered with only hya/hashline disabled: {tools:?}"
            );
        }
        // Standard bare `edit` schema has required `old` & `new` properties (not `edits`).
        let edit_schema = reqs[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "edit")
            .unwrap();
        let props = &edit_schema["function"]["parameters"]["properties"];
        assert!(
            props.get("old").is_some()
                && props.get("new").is_some()
                && props.get("edits").is_none(),
            "expected standard bare edit schema when hya/hashline is disabled: {edit_schema}"
        );
    }

    // --- B: disable hya/network -> air-gapped (no webfetch/websearch) ---
    {
        let env = E2eEnvBuilder::new()
            .disable_builtin_bundle("hya/network")
            .scripts(vec![
                tool_step("webfetch", json!({"url": "http://127.0.0.1:9/blocked"})),
                text_step("AIRGAPPED_OK"),
            ])
            .build()
            .await
            .expect("disable network env");

        let session = env.create_session().await.unwrap();
        let turn = env
            .prompt(session, "verify network tools disabled")
            .await
            .unwrap();
        assert!(
            turn.error_message.is_empty(),
            "air-gapped turn error: {}",
            turn.error_message
        );
        assert_eq!(turn.state, pb::TurnState::Finished as i32);

        let reqs = env.fake.requests().unwrap();
        let tools = offered_tool_names(&reqs[0]);
        assert!(
            !tools.iter().any(|t| t == "webfetch" || t == "websearch"),
            "air-gapped profile must omit webfetch/websearch: {tools:?}"
        );
        assert!(
            tools.iter().any(|t| t == "read") && tools.iter().any(|t| t == "task"),
            "other bundles must remain active: {tools:?}"
        );
    }

    // --- C: disable hya/multi-agent -> hides multi-agent tools & agent() in code-mode ---
    {
        let env = E2eEnvBuilder::new()
            .disable_builtin_bundle("hya/multi-agent")
            .code_mode("with_tools")
            .project_file("notes.txt", b"CODE_MODE_SINGLE_AGENT_OK\n".to_vec())
            .scripts(vec![
                tool_step(
                    "code-mode__run",
                    json!({
                        "script": "const r = await tools.read({ path: 'notes.txt' }); return { r, agentType: typeof agent, agentsType: typeof agents };"
                    }),
                ),
                tool_step(
                    "code-mode__run",
                    json!({
                        "script": "return await agent({ agent: 'hya-scout', prompt: 'blocked' });"
                    }),
                ),
                text_step("MULTI_AGENT_DISABLED_OK"),
            ])
            .build()
            .await
            .expect("disable multi-agent env");

        let session = env.create_session().await.unwrap();
        let turn = env
            .prompt(session, "verify code-mode without hya/multi-agent")
            .await
            .unwrap();
        assert!(
            turn.error_message.is_empty(),
            "disable multi-agent turn error: {}",
            turn.error_message
        );
        assert_eq!(turn.state, pb::TurnState::Finished as i32);

        let reqs = env.fake.requests().unwrap();
        let tools = offered_tool_names(&reqs[0]);
        for removed in ["task", "list_agents", "search_agent", "archive"] {
            assert!(
                !tools.iter().any(|t| t == removed),
                "multi-agent tool `{removed}` must be absent when hya/multi-agent is disabled: {tools:?}"
            );
        }
        assert!(
            tools.iter().any(|t| t == "code-mode__run"),
            "core code-mode__run must remain available when hya/multi-agent is disabled: {tools:?}"
        );
        let desc = offered_tool_description(&reqs[0], "code-mode__run")
            .expect("code-mode__run description");
        assert!(
            !desc.contains("agents.run"),
            "code-mode__run description must omit agents.run when hya/multi-agent is disabled: {desc}"
        );

        let followups = all_requests_json(&reqs, 1);
        assert!(
            followups.contains("CODE_MODE_SINGLE_AGENT_OK")
                && followups.contains("agentType")
                && followups.contains("undefined"),
            "expected tools.read to succeed and typeof agent === undefined: {followups}"
        );
        assert!(
            followups.contains("child agent execution is not enabled"),
            "expected blocked agent() script to report disabled child agent execution: {followups}"
        );
    }

    // --- D: disable hya/session-title -> the prompt is answered, no title call ---
    {
        let env = E2eEnvBuilder::new()
            .disable_builtin_bundle("hya/session-title")
            .scripts(vec![text_step("UNTITLED_OK")])
            .build()
            .await
            .expect("disable session-title env");
        env.fake.set_title_reply("Must not appear").unwrap();

        let session = env.create_session().await.unwrap();
        let turn = env.prompt(session, "answer without a title").await.unwrap();
        assert!(
            turn.error_message.is_empty(),
            "untitled turn error: {}",
            turn.error_message
        );
        assert_eq!(turn.state, pb::TurnState::Finished as i32);
        let info: Value = reqwest::get(format!("{}/v2/sessions/{session}", env.backend.url))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(info["title"].is_null(), "{info}");
        assert!(env.fake.title_requests().unwrap().is_empty());
    }
}

/// The multi-agent tools: none exists without `hya/multi-agent`.
const MULTI_AGENT_TOOLS: [&str; 6] = [
    "task",
    "wait",
    "report",
    "archive",
    "list_agents",
    "search_agent",
];

/// Details of the `mark` startup marks in a JSONL trace.
fn trace_marks(trace: &str, mark: &str) -> Vec<String> {
    trace
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|value| value["mark"] == mark)
        .map(|value| value["detail"].as_str().unwrap().to_owned())
        .collect()
}

/// Service ids of the `native_service` startup marks in a JSONL trace.
fn native_service_marks(trace: &str) -> Vec<String> {
    trace_marks(trace, "native_service")
}

/// Details of the `mark` startup marks a served backend recorded.
fn backend_marks(backend: &hya_e2e::BackendProcess, mark: &str) -> Vec<String> {
    backend
        .startup_marks(mark)
        .unwrap()
        .iter()
        .map(|value| value["detail"].as_str().unwrap().to_owned())
        .collect()
}

/// T2.59 — Bare starts no multi-agent runtime: `--bare serve` and `--bare
/// exec` record no `native_service` startup mark and offer none of the
/// multi-agent tools, while the full set starts `hya/multi-agent`'s service.
#[tokio::test]
async fn bare_startup_starts_no_multi_agent_service() {
    // 1. `--bare serve`.
    let serve = E2eEnvBuilder::new()
        .bare(true)
        .agent("hya-bare")
        .startup_trace()
        .scripts(vec![text_step("BARE_SERVE_NO_SERVICE")])
        .build()
        .await
        .expect("bare serve env");
    let session = serve.create_session().await.unwrap();
    let turn = serve.prompt(session, "bare serve turn").await.unwrap();
    assert!(turn.error_message.is_empty(), "{}", turn.error_message);
    let services = serve.backend.startup_marks("native_service").unwrap();
    assert!(services.is_empty(), "bare serve started {services:?}");
    let tools = offered_tool_names(&serve.fake.requests().unwrap()[0]);
    for tool in MULTI_AGENT_TOOLS {
        assert!(
            !tools.iter().any(|t| t == tool),
            "bare serve offers `{tool}`: {tools:?}"
        );
    }

    // 2. `--bare exec`.
    let headless = E2eEnvBuilder::new()
        .scripts(vec![text_step("BARE_EXEC_NO_SERVICE")])
        .build_headless()
        .await
        .expect("headless bare env");
    let trace = headless.root.join("bare-exec-trace.jsonl");
    let mut exec = headless.command();
    exec.env("HYA_STARTUP_TRACE_FILE", &trace)
        .args(["--bare", "--model", "fake/model", "--yolo", "--db"])
        .arg(headless.root.join("bare-exec.db"))
        .args(["exec", "--json", "bare exec turn"]);
    let out = tokio::time::timeout(Duration::from_secs(30), exec.output())
        .await
        .expect("bare exec timed out")
        .expect("spawn bare exec");
    assert!(
        out.status.success(),
        "bare exec failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let services = native_service_marks(&std::fs::read_to_string(&trace).unwrap());
    assert!(services.is_empty(), "bare exec started {services:?}");
    let tools = offered_tool_names(&headless.fake.requests().unwrap()[0]);
    for tool in MULTI_AGENT_TOOLS {
        assert!(
            !tools.iter().any(|t| t == tool),
            "bare exec offers `{tool}`: {tools:?}"
        );
    }

    // 3. The full set starts the multi-agent service.
    let full = E2eEnvBuilder::new()
        .startup_trace()
        .scripts(vec![text_step("FULL_SERVICE")])
        .build()
        .await
        .expect("full serve env");
    let session = full.create_session().await.unwrap();
    full.prompt(session, "full serve turn").await.unwrap();
    let services: Vec<String> = full
        .backend
        .startup_marks("native_service")
        .unwrap()
        .iter()
        .map(|mark| mark["detail"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        services.iter().any(|service| service == "multi-agent"),
        "the full set did not start hya/multi-agent's service: {services:?}"
    );
}

/// The services every runtime starts while it is built (`service` startup
/// marks): the catalog-scope sweeper releases idle Project scopes and their
/// processes. No MCP server is configured, so no deferred MCP reconcile runs.
const KERNEL_SERVICES: &[&str] = &["catalog_scope_sweeper"];

/// T2.60 — Bare startup spawns only kernel services: `--bare serve` records
/// exactly [`KERNEL_SERVICES`] as `service` marks, `--bare exec` records those
/// plus the headless permission `reject_responder` (no user answers an ask),
/// and neither records a `native_service` mark. The full set records a
/// superset of the bare serve services.
#[tokio::test]
async fn bare_startup_spawns_only_kernel_services() {
    let kernel = KERNEL_SERVICES
        .iter()
        .map(|service| (*service).to_owned())
        .collect::<BTreeSet<_>>();

    // 1. `--bare serve`.
    let serve = E2eEnvBuilder::new()
        .bare(true)
        .agent("hya-bare")
        .startup_trace()
        .scripts(vec![text_step("BARE_SERVE_KERNEL_SERVICES")])
        .build()
        .await
        .expect("bare serve env");
    let session = serve.create_session().await.unwrap();
    let turn = serve.prompt(session, "bare serve turn").await.unwrap();
    assert!(turn.error_message.is_empty(), "{}", turn.error_message);
    let services = backend_marks(&serve.backend, "service");
    assert_eq!(
        services.iter().cloned().collect::<BTreeSet<_>>(),
        kernel,
        "bare serve services: {services:?}"
    );
    assert_eq!(services.len(), kernel.len(), "{services:?}");
    let native = backend_marks(&serve.backend, "native_service");
    assert!(native.is_empty(), "bare serve started {native:?}");

    // 2. `--bare exec`.
    let headless = E2eEnvBuilder::new()
        .scripts(vec![text_step("BARE_EXEC_KERNEL_SERVICES")])
        .build_headless()
        .await
        .expect("headless bare env");
    let trace = headless.root.join("bare-exec-services.jsonl");
    let mut exec = headless.command();
    exec.env("HYA_STARTUP_TRACE_FILE", &trace)
        .args(["--bare", "--model", "fake/model", "--yolo", "--db"])
        .arg(headless.root.join("bare-exec-services.db"))
        .args(["exec", "--json", "bare exec turn"]);
    let out = tokio::time::timeout(Duration::from_secs(30), exec.output())
        .await
        .expect("bare exec timed out")
        .expect("spawn bare exec");
    assert!(
        out.status.success(),
        "bare exec failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let trace = std::fs::read_to_string(&trace).unwrap();
    let services = trace_marks(&trace, "service");
    let mut exec_kernel = kernel.clone();
    exec_kernel.insert("reject_responder".to_owned());
    assert_eq!(
        services.iter().cloned().collect::<BTreeSet<_>>(),
        exec_kernel,
        "bare exec services: {services:?}"
    );
    assert_eq!(services.len(), exec_kernel.len(), "{services:?}");
    let native = native_service_marks(&trace);
    assert!(native.is_empty(), "bare exec started {native:?}");

    // 3. The full set starts a superset.
    let full = E2eEnvBuilder::new()
        .startup_trace()
        .scripts(vec![text_step("FULL_SERVICES")])
        .build()
        .await
        .expect("full serve env");
    let session = full.create_session().await.unwrap();
    full.prompt(session, "full serve turn").await.unwrap();
    let services = backend_marks(&full.backend, "service")
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert!(
        services.is_superset(&kernel),
        "full serve services {services:?} miss part of {kernel:?}"
    );
    assert!(
        !backend_marks(&full.backend, "native_service").is_empty(),
        "the full set started no native service"
    );
}

/// T1.26 — With `hya/agent-channels` disabled there is no mail surface: no
/// `channel://` scheme, no `send`/`list_channel` tools, and no BundleApi. The
/// rest of the full set, multi-agent included, stays active.
#[tokio::test]
async fn agent_channels_disabled_has_no_mail_surface() {
    let env = E2eEnvBuilder::new()
        .disable_builtin_bundle("hya/agent-channels")
        .scripts(vec![
            tool_step("read", json!({"path": "channel://main?last=5"})),
            text_step("CHANNELS_DISABLED_OK"),
        ])
        .build()
        .await
        .expect("disable agent-channels env");

    let session = env.create_session().await.unwrap();
    let turn = env
        .prompt(session, "read a channel without hya/agent-channels")
        .await
        .unwrap();
    assert!(
        turn.error_message.is_empty(),
        "channels-disabled turn error: {}",
        turn.error_message
    );
    assert_eq!(turn.state, pb::TurnState::Finished as i32);

    let reqs = env.fake.requests().unwrap();
    let tools = offered_tool_names(&reqs[0]);
    for removed in ["send", "list_channel"] {
        assert!(
            !tools.iter().any(|t| t == removed),
            "channel tool `{removed}` must be absent when hya/agent-channels is disabled: {tools:?}"
        );
    }
    for kept in ["read", "task", "list_agents"] {
        assert!(
            tools.iter().any(|t| t == kept),
            "`{kept}` must remain offered with only hya/agent-channels disabled: {tools:?}"
        );
    }
    let followups = all_requests_json(&reqs, 1);
    assert!(
        followups.contains(UNKNOWN_CHANNEL_SCHEME),
        "`read channel://` must fail as an unknown scheme: {followups}"
    );

    let inbox = env
        .get_json(&format!(
            "/v2/sessions/{session}/bundles/hya%2Fagent-channels/inbox"
        ))
        .await
        .expect_err("agent-channels BundleApi must not be served when the bundle is disabled");
    assert!(
        inbox.to_string().contains("-> 404"),
        "expected 404 from the disabled agent-channels BundleApi: {inbox}"
    );
}

/// T1.26 — With `hya/agent-channels` disabled and `hya/multi-agent` enabled, a
/// lead spawns a worker and the worker's answer reaches the lead.
#[tokio::test]
async fn multi_agent_without_agent_channels_delivers_to_the_lead() {
    const LEAD: &str = "delegate without agent-channels";
    let env = E2eEnvBuilder::new()
        .disable_builtin_bundle("hya/agent-channels")
        .route(
            "MARKER_NO_CHANNELS_WORKER",
            vec![text_step("NO_CHANNELS_WORKER_ANSWER")],
        )
        .build()
        .await
        .expect("channels-disabled multi-agent env");

    let session = env.create_session().await.unwrap();
    env.fake
        .route_session(
            LEAD,
            [
                tool_step(
                    "task",
                    json!({
                        "description": "worker without channels",
                        "prompt": "do the unit",
                        "subagent_type": "hya-task",
                        "inline_agent": {
                            "prompt": "MARKER_NO_CHANNELS_WORKER You are a worker."
                        }
                    }),
                ),
                text_step("LEAD_SPAWNED"),
                text_step("LEAD_GOT_ANSWER"),
                text_step("LEAD_EXTRA"),
            ],
        )
        .unwrap();
    let turn = env.prompt(session, LEAD).await.unwrap();
    assert!(
        turn.error_message.is_empty(),
        "channels-disabled lead turn error: {}",
        turn.error_message
    );
    env.wait_route_contains(LEAD, "NO_CHANNELS_WORKER_ANSWER", Duration::from_secs(30))
        .await
        .expect("worker answer reaches the lead");
}

/// Which built-in bundles a T1.27 composition cell enables.
#[derive(Clone, Copy)]
enum Composition {
    /// The default profile: every first-party bundle.
    Full,
    /// `bundles.builtin.profile: bare` plus these bundles and, transitively,
    /// the bundles their manifests `requires`.
    Enable(&'static [&'static str]),
}

/// Tools the core registers without any bundle (ADR-0040 §6).
const CORE_TOOLS: [&str; 8] = [
    "read", "write", "edit", "bash", "grep", "todo", "rewrite", "skill",
];

/// One table of composition cells; each row is also its own test so the
/// cells run in parallel under the per-test limit.
macro_rules! composition_cells {
    ($($name:ident: $composition:expr;)*) => {
        const COMPOSITION_CELLS: &[(&str, Composition)] =
            &[$((stringify!($name), $composition)),*];
        $(
            #[tokio::test]
            async fn $name() {
                run_composition_cell($composition).await;
            }
        )*
    };
}

composition_cells! {
    composition_bare: Composition::Enable(&[]);
    composition_full: Composition::Full;
    composition_alone_hashline: Composition::Enable(&["hya/hashline"]);
    composition_alone_coding_extras: Composition::Enable(&["hya/coding-extras"]);
    composition_alone_multi_agent: Composition::Enable(&["hya/multi-agent"]);
    composition_alone_network: Composition::Enable(&["hya/network"]);
    composition_alone_core_skills: Composition::Enable(&["hya/core-skills"]);
    composition_alone_core_commands: Composition::Enable(&["hya/core-commands"]);
    composition_alone_core_agents: Composition::Enable(&["hya/core-agents"]);
    composition_alone_agent_channels: Composition::Enable(&["hya/agent-channels"]);
    composition_alone_goal: Composition::Enable(&["hya/goal"]);
    composition_alone_loop: Composition::Enable(&["hya/loop"]);
    composition_alone_workflow: Composition::Enable(&["hya/workflow"]);
    composition_alone_plan: Composition::Enable(&["hya/plan"]);
    composition_alone_basic_tui_components: Composition::Enable(&["hya/basic-tui-components"]);
    composition_alone_compaction: Composition::Enable(&["hya/compaction"]);
    composition_alone_workspace_files: Composition::Enable(&["hya/workspace-files"]);
    composition_alone_provider_anthropic: Composition::Enable(&["hya/provider-anthropic"]);
    composition_alone_provider_google: Composition::Enable(&["hya/provider-google"]);
    composition_alone_provider_openai: Composition::Enable(&["hya/provider-openai"]);
    composition_alone_provider_grok: Composition::Enable(&["hya/provider-grok"]);
    composition_alone_session_title: Composition::Enable(&["hya/session-title"]);
    composition_alone_direct_shell: Composition::Enable(&["hya/direct-shell"]);
    composition_pair_plan_goal: Composition::Enable(&["hya/plan", "hya/goal"]);
    composition_pair_hashline_coding_extras: Composition::Enable(&["hya/hashline", "hya/coding-extras"]);
    composition_pair_multi_agent_agent_channels: Composition::Enable(&["hya/multi-agent", "hya/agent-channels"]);
    composition_pair_workflow_multi_agent: Composition::Enable(&["hya/workflow", "hya/multi-agent"]);
}

/// T1.27 — a first-party bundle added without an alone cell fails here.
#[test]
fn composition_cells_cover_every_first_party_bundle() {
    for bundle in hya_bundle::FIRST_PARTY_BUNDLES {
        assert!(
            COMPOSITION_CELLS.iter().any(|(_, composition)| matches!(
                composition,
                Composition::Enable([only]) if only == bundle
            )),
            "no composition cell enables `{bundle}` alone"
        );
    }
}

fn first_party_bundle(id: &str) -> &'static hya_bundle::Bundle {
    hya_bundle_tooling::install_source_preparer();
    let catalog = hya_bundle::first_party_bundle_optional(id)
        .unwrap()
        .unwrap_or_else(|| panic!("first-party bundle `{id}` is not on disk"));
    &catalog.bundles()[0]
}

/// The bundle ids a composition enables, prerequisites included.
fn composition_set(composition: Composition) -> BTreeSet<&'static str> {
    let Composition::Enable(roots) = composition else {
        return hya_bundle::FIRST_PARTY_BUNDLES.iter().copied().collect();
    };
    let mut set = BTreeSet::new();
    let mut pending: Vec<&str> = roots.to_vec();
    while let Some(id) = pending.pop() {
        let id = hya_bundle::FIRST_PARTY_BUNDLES
            .iter()
            .copied()
            .find(|known| *known == id)
            .unwrap_or_else(|| panic!("`{id}` is not a first-party bundle"));
        if set.insert(id) {
            pending.extend(first_party_bundle(id).requires().iter().map(String::as_str));
        }
    }
    set
}

/// T1.27 — boot `serve` on one composition, run one turn, and check that only
/// the set's tools, native services and hooks, bundles, APIs, and agents exist.
async fn run_composition_cell(composition: Composition) {
    let set = composition_set(composition);
    let bundles: Vec<&hya_bundle::Bundle> = set.iter().map(|id| first_party_bundle(id)).collect();
    let mut builder = E2eEnvBuilder::new()
        .startup_trace()
        .project_file("composition.txt", b"COMPOSITION_NEEDLE\n".to_vec())
        .scripts(vec![
            tool_step("read", json!({"path": "composition.txt"})),
            text_step("COMPOSITION_OK"),
        ]);
    if let Composition::Enable(_) = composition {
        builder = builder.builtin_bundles(&set.iter().copied().collect::<Vec<_>>());
    }
    let env = builder.build().await.expect("composition env");
    let with_core_agents = set.contains("hya/core-agents");

    // A session created without an agent runs the catalog's default agent.
    let session = env
        .client
        .create_session(&pb::CreateSessionRequest {
            model: env.model.clone(),
            workdir: Some(env.backend.workdir_str()),
            ..Default::default()
        })
        .await
        .unwrap()
        .session
        .unwrap();
    let default_agent = if with_core_agents {
        "hya-main"
    } else {
        "hya-bare"
    };
    assert_eq!(session.agent, default_agent, "{set:?}");
    let session: SessionId = session.id.parse().unwrap();
    let turn = env.prompt(session, "read composition.txt").await.unwrap();
    assert!(
        turn.error_message.is_empty(),
        "{set:?} turn error: {}",
        turn.error_message
    );
    assert_eq!(turn.state, pb::TurnState::Finished as i32, "{set:?}");
    let reqs = env.fake.requests().unwrap();
    assert!(
        all_requests_json(&reqs, 1).contains("COMPOSITION_NEEDLE"),
        "{set:?}: `read` result missing from the follow-up request"
    );

    // Tools: the core's plus the ones the set's manifests declare.
    let declared_tools: BTreeSet<&str> = bundles
        .iter()
        .flat_map(|bundle| bundle.tools())
        .map(|tool| tool.local_id.as_str())
        .chain(CORE_TOOLS)
        .collect();
    let offered = offered_tool_names(&reqs[0]);
    for tool in &offered {
        assert!(
            declared_tools.contains(tool.as_str()),
            "{set:?} offers `{tool}`, which no enabled bundle declares: {offered:?}"
        );
    }

    // Services and hooks: exactly the set's native bundles installed theirs.
    let marked: Vec<String> = env
        .backend
        .startup_marks("native_bundle")
        .unwrap()
        .iter()
        .map(|mark| {
            let detail: Value = serde_json::from_str(mark["detail"].as_str().unwrap()).unwrap();
            detail["bundle"].as_str().unwrap().to_owned()
        })
        .collect();
    let native: Vec<&str> = bundles
        .iter()
        .filter(|bundle| {
            // Provider-only bundles register their kinds at config time, not
            // through the engine's native install (no `native_bundle` mark).
            bundle.runtime().is_some_and(|runtime| {
                runtime.kind == hya_bundle::PreparedRuntimeKind::Native
                    && runtime.capabilities != [hya_bundle::PreparedNativeCapability::Providers]
            })
        })
        .map(|bundle| bundle.identity().id.as_str())
        .collect();
    let mut marked_sorted = marked.clone();
    marked_sorted.sort();
    assert_eq!(
        marked_sorted, native,
        "{set:?}: native bundles that installed services and hooks"
    );

    // Bundles: the first-party inventory is exactly the set, all active.
    let listed = env.get_json("/v2/bundles").await.unwrap();
    let first_party: Vec<&Value> = listed["bundles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["scope"] == "first_party")
        .collect();
    let listed_ids: BTreeSet<&str> = first_party
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed_ids, set, "first-party bundles listed");
    for row in &first_party {
        assert_eq!(row["state"], "active", "{set:?}: {row}");
    }

    // BundleApis: only the set's bundles serve endpoints.
    let apis = env
        .get_json(&format!("/v2/bundle-apis?session={session}"))
        .await
        .unwrap();
    for api in apis["apis"].as_array().into_iter().flatten() {
        let bundle = api["bundle"].as_str().unwrap();
        assert!(set.contains(bundle), "{set:?} serves an API of `{bundle}`");
    }

    // Agents: `hya-bare` only without a bundle default, else the set's agents.
    let agents = env.list_agents().await.unwrap();
    let names: BTreeSet<&str> = agents["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["name"].as_str().unwrap())
        .collect();
    let declared_agents: BTreeSet<&str> = bundles
        .iter()
        .flat_map(|bundle| bundle.agents())
        .map(|agent| agent.id.as_str())
        .collect();
    assert_eq!(names.contains("hya-bare"), !with_core_agents, "{names:?}");
    for name in &names {
        assert!(
            *name == "hya-bare" || declared_agents.contains(name),
            "{set:?} lists agent `{name}`, which no enabled bundle declares"
        );
    }
}

/// Seed a realistic pre-Phase-0 v1 SQLite database with a session, user+assistant
/// text containing `marker`, a legacy `context_status` event, and a `resident_actor_claim`.
async fn seed_v1_sessions_db(db_path: &Path, workdir: &Path, marker: &str) -> SessionId {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&opts).await.unwrap();

    let v1_schema = r#"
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
    sqlx::raw_sql(v1_schema).execute(&mut conn).await.unwrap();

    let session = SessionId::new();
    let child = SessionId::new();
    let owner = OwnerRunId::new();
    let user_msg = MessageId::new();
    let assistant_msg = MessageId::new();
    let user_part = PartId::new();
    let assistant_part = PartId::new();
    let workdir_str = workdir.display().to_string();

    sqlx::query(
        "INSERT INTO session (id, parent_id, agent, model, workdir, title, permission, created_at, updated_at, project_id, kind) \
         VALUES (?, NULL, 'hya-main', 'hya/offline', ?, 'Legacy v1 Session', '{}', 1000, 2000, NULL, 'project')",
    )
    .bind(session.storage_key())
    .bind(&workdir_str)
    .execute(&mut conn)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO resident_actor_claim (actor_id, root_session_id, epoch, owner_run_id, state) \
         VALUES (?, ?, 2, ?, 'active')",
    )
    .bind(child.storage_key())
    .bind(session.storage_key())
    .bind(owner.as_uuid().as_bytes().as_slice())
    .execute(&mut conn)
    .await
    .unwrap();

    let events = vec![
        json!({
            "type": "session_created",
            "session": session,
            "parent": null,
            "agent": "hya-main",
            "model": "hya/offline",
            "workdir": workdir_str,
            "project_id": null,
            "kind": "project"
        }),
        json!({
            "type": "message_started",
            "session": session,
            "message": user_msg,
            "role": Role::User,
            "agent": "hya-main",
            "model": "hya/offline"
        }),
        json!({
            "type": "text_replace",
            "session": session,
            "message": user_msg,
            "part": user_part,
            "text": "v1 user question"
        }),
        json!({
            "type": "message_finished",
            "session": session,
            "message": user_msg,
            "role": Role::User,
            "finish": FinishReason::Stop
        }),
        json!({
            "type": "message_started",
            "session": session,
            "message": assistant_msg,
            "role": Role::Assistant,
            "agent": "hya-main",
            "model": "hya/offline"
        }),
        json!({
            "type": "text_replace",
            "session": session,
            "message": assistant_msg,
            "part": assistant_part,
            "text": marker
        }),
        // Legacy v1 domain event that `hya-migration` converts to `Event::Extension`.
        json!({
            "type": "context_status",
            "session": session,
            "used_tokens": 1200,
            "budget_tokens": 8000,
            "context_window": 32000
        }),
        json!({
            "type": "message_finished",
            "session": session,
            "message": assistant_msg,
            "role": Role::Assistant,
            "finish": FinishReason::Stop
        }),
    ];

    for (idx, event) in events.into_iter().enumerate() {
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, ?)")
            .bind(session.storage_key())
            .bind(serde_json::to_string(&event).unwrap())
            .bind(1000_i64 + idx as i64)
            .execute(&mut conn)
            .await
            .unwrap();
    }

    conn.close().await.unwrap();
    session
}

/// T2.58 — Standalone `hya-migration` CLI E2E:
/// `check` (read-only) -> `run` (with SHA-256 backup) -> v2 `hya` replay (`sessions` +
/// `tail-session`) -> `rollback` (byte-for-byte restoration + v2 rejection of restored v1 DB).
#[tokio::test]
async fn hya_migration_check_run_v2_replay_and_rollback() {
    let hya_bin = default_backend_bin();
    let migration_bin = default_migration_bin();
    assert!(
        hya_bin.is_file(),
        "hya binary missing at {}",
        hya_bin.display()
    );
    assert!(
        migration_bin.is_file(),
        "hya-migration binary missing at {} (run: cargo build -p hya-migration --bin hya-migration)",
        migration_bin.display()
    );

    let scratch = TempCleanup(unique_temp_dir("hya-e2e-migration").unwrap());
    let home = scratch.0.join("home");
    let config_dir = scratch.0.join("config/hya");
    let data_dir = scratch.0.join("data");
    let project_dir = scratch.0.join("project");
    let bundles_dir = project_dir.join(".hya/bundles");
    let legacy_bundle_dir = bundles_dir.join("acme-legacy");
    let backup_dir = scratch.0.join("migration-backup");

    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&legacy_bundle_dir).unwrap();

    let db_path = scratch.0.join("sessions.db");
    let config_path = config_dir.join("config.yaml");
    let tui_toml_path = config_dir.join("tui.toml");
    let bundle_yaml_path = legacy_bundle_dir.join("bundle.yaml");

    const MARKER: &str = "MIGRATED_V1_CONVERSATION_MARKER";
    let session_id = seed_v1_sessions_db(&db_path, &project_dir, MARKER).await;

    std::fs::write(
        &config_path,
        "default_model: hya/offline\nproviders: {}\ntools:\n  websearch:\n    enabled: false\n",
    )
    .unwrap();
    std::fs::write(
        &tui_toml_path,
        "theme = \"dark\"\n[layout]\npane_order = [\"subagents\", \"workflows\"]\n",
    )
    .unwrap();
    std::fs::write(
        &bundle_yaml_path,
        "kind: Bundle\nidentity:\n  id: acme/legacy\n  version: 1.0.0\n  publisher: acme\n",
    )
    .unwrap();

    // Snapshot original v1 file bytes before touching anything.
    let orig_db = std::fs::read(&db_path).unwrap();
    let orig_config = std::fs::read(&config_path).unwrap();
    let orig_tui = std::fs::read(&tui_toml_path).unwrap();
    let orig_bundle = std::fs::read(&bundle_yaml_path).unwrap();

    let run_hya = |args: &[&str]| {
        Command::new(&hya_bin)
            .args(args)
            .current_dir(&project_dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", scratch.0.join("config"))
            .env("XDG_DATA_HOME", &data_dir)
            .env("XDG_STATE_HOME", scratch.0.join("state"))
            .env("XDG_CACHE_HOME", scratch.0.join("cache"))
            .output()
            .expect("spawn hya")
    };

    let run_migration = |args: &[&str]| {
        Command::new(&migration_bin)
            .args(args)
            .current_dir(&project_dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", scratch.0.join("config"))
            .env("XDG_DATA_HOME", &data_dir)
            .output()
            .expect("spawn hya-migration")
    };

    // 1. Unmigrated v1 DB must be rejected cleanly by v2 `hya`.
    let db_str = db_path.display().to_string();
    let cfg_str = config_path.display().to_string();
    let tui_str = tui_toml_path.display().to_string();
    let bundles_str = bundles_dir.display().to_string();
    let backup_str = backup_dir.display().to_string();

    let pre_check_hya = run_hya(&["--db", &db_str, "sessions"]);
    assert!(
        !pre_check_hya.status.success(),
        "v2 hya must refuse unmigrated v1 database"
    );
    let pre_err = format!(
        "{}{}",
        String::from_utf8_lossy(&pre_check_hya.stdout),
        String::from_utf8_lossy(&pre_check_hya.stderr)
    );
    assert!(
        pre_err.contains("hya-migration"),
        "expected v1 DB rejection to direct user to hya-migration, got: {pre_err}"
    );

    // 2. `hya-migration check` detects v1 artifacts without mutating disk.
    let check_before = run_migration(&[
        "--json",
        "check",
        "--db",
        &db_str,
        "--config",
        &cfg_str,
        "--tui-toml",
        &tui_str,
        "--bundles-dir",
        &bundles_str,
    ]);
    assert!(
        check_before.status.success(),
        "hya-migration check failed: {}",
        String::from_utf8_lossy(&check_before.stderr)
    );
    let check_json: Value = serde_json::from_slice(&check_before.stdout).unwrap();
    assert_eq!(check_json["needs_migration"], true, "{check_json}");
    assert_eq!(std::fs::read(&db_path).unwrap(), orig_db);
    assert_eq!(std::fs::read(&config_path).unwrap(), orig_config);
    assert_eq!(std::fs::read(&tui_toml_path).unwrap(), orig_tui);
    assert_eq!(std::fs::read(&bundle_yaml_path).unwrap(), orig_bundle);

    // 3. `hya-migration run` writes SHA-256 backup manifest and atomically upgrades to v2.
    let run_out = run_migration(&[
        "--json",
        "run",
        "--db",
        &db_str,
        "--config",
        &cfg_str,
        "--tui-toml",
        &tui_str,
        "--bundles-dir",
        &bundles_str,
        "--backup-dir",
        &backup_str,
    ]);
    assert!(
        run_out.status.success(),
        "hya-migration run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_json: Value = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(run_json["db"]["migrated"], true, "{run_json}");
    assert_eq!(run_json["db"]["store_verified"], true, "{run_json}");
    assert_eq!(run_json["config"]["migrated"], true, "{run_json}");
    assert!(
        backup_dir.join("manifest.json").is_file(),
        "missing SHA-256 backup manifest"
    );

    // 4. Subsequent `hya-migration check` reports clean v2 state.
    let check_after = run_migration(&[
        "--json",
        "check",
        "--db",
        &db_str,
        "--config",
        &cfg_str,
        "--tui-toml",
        &tui_str,
        "--bundles-dir",
        &bundles_str,
    ]);
    assert!(check_after.status.success());
    let check_after_json: Value = serde_json::from_slice(&check_after.stdout).unwrap();
    assert_eq!(
        check_after_json["needs_migration"], false,
        "{check_after_json}"
    );

    // 5. Real v2 `hya` replays the migrated SQLite database cleanly.
    let sessions_out = run_hya(&["--db", &db_str, "sessions"]);
    assert!(
        sessions_out.status.success(),
        "v2 hya sessions failed on migrated DB: stderr={}",
        String::from_utf8_lossy(&sessions_out.stderr)
    );
    let sessions_stdout = String::from_utf8_lossy(&sessions_out.stdout);
    let session_str = session_id.to_string();
    assert!(
        sessions_stdout.contains(&session_str),
        "migrated session {session_str} missing from `hya sessions`: {sessions_stdout}"
    );

    let tail_out = run_hya(&["--db", &db_str, "tail-session", &session_str]);
    assert!(
        tail_out.status.success(),
        "v2 hya tail-session failed on migrated DB: stderr={}",
        String::from_utf8_lossy(&tail_out.stderr)
    );
    let tail_stdout = String::from_utf8_lossy(&tail_out.stdout);
    assert!(
        tail_stdout.contains(MARKER),
        "migrated assistant message marker missing from tail-session: {tail_stdout}"
    );
    assert!(
        tail_stdout.contains("\"type\":\"extension\"")
            && tail_stdout.contains("hya/compaction")
            && tail_stdout.contains("context_status"),
        "expected legacy context_status event to replay as v2 Event::Extension: {tail_stdout}"
    );

    // 6. `hya-migration rollback` verifies SHA-256 manifest and restores exact v1 bytes.
    let rollback_out = run_migration(&["--json", "rollback", "--backup", &backup_str]);
    assert!(
        rollback_out.status.success(),
        "hya-migration rollback failed: {}",
        String::from_utf8_lossy(&rollback_out.stderr)
    );
    let rollback_json: Value = serde_json::from_slice(&rollback_out.stdout).unwrap();
    assert!(
        rollback_json["verified_files"].as_u64().unwrap_or(0) >= 4,
        "expected >= 4 SHA-256 verified backup files: {rollback_json}"
    );

    assert_eq!(std::fs::read(&db_path).unwrap(), orig_db);
    assert_eq!(std::fs::read(&config_path).unwrap(), orig_config);
    assert_eq!(std::fs::read(&tui_toml_path).unwrap(), orig_tui);
    assert_eq!(std::fs::read(&bundle_yaml_path).unwrap(), orig_bundle);

    // Confirm restored DB is v1 again (rejected by v2 `hya`).
    let post_rollback_hya = run_hya(&["--db", &db_str, "sessions"]);
    assert!(
        !post_rollback_hya.status.success(),
        "rolled-back v1 DB must once again be rejected by v2 hya"
    );
}

/// The config of a bare selection plus `enable`, a provider `p` of `kind` and
/// an OpenAI-compatible provider `local`, both served by FakeLlm at `base`.
fn provider_bundle_config(kind: &str, enable: &[&str], base: &str, api_key: bool) -> String {
    let key = if api_key {
        "    api_key: e2e-test-key\n"
    } else {
        ""
    };
    format!(
        "schema_version: 2\ndefault_model: local/model\nproviders:\n  p:\n    kind: {kind}\n    base_url: {base}\n{key}    models:\n      - id: model\n  local:\n    kind: openai\n    base_url: {base}\n    api_key: e2e-test-key\n    models:\n      - id: model\npermission:\n  model: allow\n  rules: []\nbundles:\n  builtin:\n    profile: bare\n    enable: [{}]\n",
        enable.join(", ")
    )
}

/// T2.63 — bare plus one provider bundle against fake wire streams.
#[tokio::test]
async fn bare_plus_one_provider_bundle_matrix() {
    // Each kind's bundle, path, and the auth headers it must put on the wire.
    type Case = (
        &'static str,
        &'static str,
        &'static str,
        &'static [(&'static str, &'static str)],
    );
    let cases: [Case; 5] = [
        (
            "hya/provider-anthropic",
            "anthropic",
            "/v1/messages",
            &[
                ("x-api-key", "e2e-test-key"),
                ("anthropic-version", "2023-06-01"),
            ],
        ),
        (
            "hya/provider-google",
            "google",
            "/v1/v1beta/models/model:streamGenerateContent",
            &[("x-goog-api-key", "e2e-test-key")],
        ),
        (
            "hya/provider-openai",
            "openai-response",
            "/v1/responses",
            &[("authorization", "Bearer e2e-test-key")],
        ),
        (
            "hya/provider-openai",
            "openai-codex",
            "/v1/responses",
            &[
                ("authorization", "Bearer codex-e2e-access"),
                ("chatgpt-account-id", "acct-e2e"),
            ],
        ),
        (
            "hya/provider-grok",
            "grok-build",
            "/v1/responses",
            &[
                ("authorization", "Bearer e2e-test-key"),
                ("x-xai-token-auth", "xai-grok-cli"),
                ("x-grok-client-identifier", "grok-cli"),
                ("x-grok-model-override", "model"),
            ],
        ),
    ];
    for (bundle, kind, path, headers) in cases {
        let env = E2eEnvBuilder::new()
            .scripts(vec![
                tool_step(
                    "write",
                    json!({"path": "wire.txt", "content": format!("{kind} wrote\n")}),
                ),
                text_step(format!("{kind} PROVIDER_BUNDLE_OK")),
            ])
            .build_headless()
            .await
            .expect("headless env");
        let codex = kind == "openai-codex";
        let hya = env.xdg_config_home.join("hya");
        std::fs::write(
            hya.join("config.yaml"),
            provider_bundle_config(kind, &[bundle], &env.fake.base_url(), !codex),
        )
        .unwrap();
        if codex {
            // A credential exactly as 0.51 writes it, valid for a long time.
            std::fs::write(
                hya.join("auth/p.yaml"),
                "type: oauth\ntoken: null\noauth_type: openai-codex\naccess_token: codex-e2e-access\nrefresh_token: codex-e2e-refresh\nexpires_at: 2099-01-01T00:00:00Z\naccount_id: acct-e2e\nid_token: null\n",
            )
            .unwrap();
        }
        let mut exec = env.command();
        exec.args(["--yolo", "--model", "p/model", "--db"])
            .arg(env.root.join("t259.db"))
            .args(["exec", "--json", "write the file then answer"]);
        let out = tokio::time::timeout(Duration::from_secs(60), exec.output())
            .await
            .expect("exec timed out")
            .expect("spawn exec");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(&format!("{kind} PROVIDER_BUNDLE_OK")),
            "{kind}: status={} stdout={stdout} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            env.read_project_file("wire.txt").unwrap(),
            format!("{kind} wrote\n")
        );
        let meta = env.fake.request_meta().unwrap();
        assert_eq!(meta.len(), 2, "{kind}: {meta:?}");
        for request in &meta {
            assert_eq!(request.path, path, "{kind}");
            for (name, value) in headers {
                assert_eq!(
                    request.headers.get(*name).map(String::as_str),
                    Some(*value),
                    "{kind} {name}: {:?}",
                    request.headers
                );
            }
        }
        // The tool result reached the second request on the kind's wire.
        let second = env.fake.requests().unwrap()[1].to_string();
        assert!(second.contains("wire.txt"), "{kind}: {second}");
    }

    // With the bundle disabled the provider is unsupported and names the
    // bundle; the OpenAI-compatible provider of the same config still answers.
    let env = E2eEnvBuilder::new()
        .scripts(vec![text_step("LOCAL_STILL_ANSWERS")])
        .build_headless()
        .await
        .expect("headless env");
    std::fs::write(
        env.xdg_config_home.join("hya/config.yaml"),
        provider_bundle_config("anthropic", &[], &env.fake.base_url(), true),
    )
    .unwrap();
    let run = |model: &str| {
        let mut exec = env.command();
        exec.args(["--yolo", "--model", model, "--db"])
            .arg(env.root.join("t259-disabled.db"))
            .args(["exec", "--json", "answer"]);
        exec
    };
    let out = tokio::time::timeout(Duration::from_secs(60), run("local/model").output())
        .await
        .expect("exec timed out")
        .expect("spawn exec");
    assert!(
        out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("LOCAL_STILL_ANSWERS"),
        "local: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = tokio::time::timeout(Duration::from_secs(60), run("p/model").output())
        .await
        .expect("exec timed out")
        .expect("spawn exec");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("kind `anthropic` is not provided by any enabled bundle")
            && text.contains("hya/provider-anthropic (disabled)"),
        "{text}"
    );
}
