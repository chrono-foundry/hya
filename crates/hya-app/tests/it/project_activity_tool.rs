//! `hya/coding-extras`' `project_activity` tool on the production runtime: it
//! lists a Project peer, a child session, and a file the peer created, but not
//! the caller or a session of another Project. The first-party libraries load
//! through the production path (build with the bundle packages co-selected).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::Path;

use hya_app::config::EngineSettings;
use hya_app::{BuiltSessionEngine, InvocationPolicy, build_session_engine_pure};
use hya_bundle::BuiltinBundleSelection;
use hya_engine::{AgentSpec, CreateSession, SessionEngine};
use hya_proto::{
    AgentName, FinishReason, ModelRef, PartProjection, ProjectId, Role, SessionId, SessionKind,
    ToolPartState,
};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::PermissionModel;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// A runtime over `hya/coding-extras` and the `hya/core-agents` roster.
struct Runtime {
    built: BuiltSessionEngine,
}

impl Runtime {
    async fn start(dir: &Path, turns: Vec<Vec<FakeStep>>) -> Self {
        hya_bundle_prepare::install_source_preparer();
        let store = SessionStore::connect(dir.join("events.db").to_str().unwrap())
            .await
            .unwrap();
        let agent = agent_spec(dir);
        let mut settings = EngineSettings::default();
        settings.set_builtin_bundles(BuiltinBundleSelection {
            enable: vec!["hya/coding-extras".to_owned(), "hya/core-agents".to_owned()],
            ..BuiltinBundleSelection::bare()
        });
        let built = build_session_engine_pure(
            store,
            ProviderRouter::new().with(std::sync::Arc::new(FakeProvider::scripted_turns(turns))),
            &agent,
            BTreeMap::new(),
            Vec::new(),
            (
                InvocationPolicy::default().with_model(PermissionModel::Danger),
                settings,
            ),
        )
        .await
        .unwrap();
        Self { built }
    }

    async fn shutdown(mut self) {
        self.built.shutdown().await.unwrap();
    }
}

fn agent_spec(workdir: &Path) -> AgentSpec {
    AgentSpec {
        name: AgentName::new("hya-main"),
        model: ModelRef::new("fake"),
        system_prompt: String::new(),
        workdir: workdir.to_path_buf(),
        reasoning: None,
    }
}

struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hya-app-{label}-{}", SessionId::new()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn tool_then_stop(name: &str, input: Value, final_text: Option<&str>) -> Vec<Vec<FakeStep>> {
    let mut second = final_text
        .map(|t| vec![FakeStep::Text(t.to_string())])
        .unwrap_or_default();
    second.push(FakeStep::Finish(FinishReason::Stop));
    vec![
        vec![
            FakeStep::ToolCall {
                name: name.into(),
                input,
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        second,
    ]
}

async fn make_project(engine: &SessionEngine, name: &str, roots: &[&Path]) -> ProjectId {
    let paths: Vec<String> = roots.iter().map(|p| path_text(p)).collect();
    engine
        .store()
        .create_project(name, &paths)
        .await
        .unwrap()
        .id
}

async fn create_sess(
    engine: &SessionEngine,
    parent: Option<SessionId>,
    agent: &str,
    workdir: &Path,
    project: Option<ProjectId>,
    kind: SessionKind,
) -> SessionId {
    engine
        .create(CreateSession {
            parent,
            agent: AgentName::new(agent),
            model: ModelRef::new("fake"),
            workdir: path_text(workdir),
            project,
            kind,
        })
        .await
        .expect("create session")
}

async fn proj_sess(
    engine: &SessionEngine,
    agent: &str,
    dir: &Path,
    project: ProjectId,
) -> SessionId {
    create_sess(
        engine,
        None,
        agent,
        dir,
        Some(project),
        SessionKind::Project,
    )
    .await
}

async fn run_prompt(
    engine: &SessionEngine,
    session: SessionId,
    agent: &str,
    workdir: &Path,
    prompt: &str,
) -> FinishReason {
    engine
        .admit_user_prompt(session, prompt.to_string())
        .await
        .unwrap();
    let mut spec = agent_spec(workdir);
    spec.name = AgentName::new(agent);
    engine
        .run_turn(session, &spec, CancellationToken::new())
        .await
        .unwrap()
}

async fn completed_tool_output(engine: &SessionEngine, session: SessionId, name: &str) -> Value {
    let proj = engine.store().read_projection(session).await.unwrap();
    proj.session
        .messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| &m.parts)
        .find_map(|p| match p {
            PartProjection::Tool {
                name: tool,
                state: ToolPartState::Completed { output, .. },
                ..
            } if tool.as_str() == name => Some(output.clone()),
            _ => None,
        })
        .expect("completed tool output")
}

#[tokio::test]
async fn project_activity_lists_project_peer_and_created_file_but_not_outsider_or_self() {
    let root = TestDir::new("project-activity");
    let outsider_root = TestDir::new("project-activity-outsider");
    let mut turns = tool_then_stop(
        "write",
        json!({"path": root.path().join("created.txt"), "content": "created"}),
        Some("write complete"),
    );
    turns.extend(tool_then_stop(
        "project_activity",
        json!({}),
        Some("activity complete"),
    ));
    let runtime = Runtime::start(root.path(), turns).await;
    let engine = runtime.built.engine();
    let engine = engine.as_ref();
    let project_p = make_project(engine, "P", &[root.path()]).await;
    let project_q = make_project(engine, "Q", &[outsider_root.path()]).await;

    let a = proj_sess(engine, "hya-main", root.path(), project_p).await;
    let b = proj_sess(engine, "hya-main", root.path(), project_p).await;
    let child = create_sess(
        engine,
        Some(a),
        "hya-main",
        root.path(),
        Some(project_p),
        SessionKind::Project,
    )
    .await;
    let outsider = proj_sess(engine, "hya-main", outsider_root.path(), project_q).await;

    for id in [b, a] {
        run_prompt(engine, id, "hya-main", root.path(), "do the requested work").await;
    }

    let output = completed_tool_output(engine, a, "project_activity").await;
    let sessions = output["sessions"].as_array().expect("sessions");
    let peer = sessions
        .iter()
        .find(|r| r["id"] == b.to_string())
        .expect("peer B");
    assert_eq!(peer["relation"], "unrelated");
    assert_eq!(peer["status"], "idle");
    assert_eq!(peer["lineage_root"], b.to_string());
    assert_eq!(peer["agent"], "hya-main");
    assert!(!sessions.iter().any(|r| r["id"] == a.to_string()));
    assert!(!sessions.iter().any(|r| r["id"] == outsider.to_string()));

    let sub = sessions
        .iter()
        .find(|r| r["id"] == child.to_string())
        .expect("subagent child of A");
    assert_eq!(sub["relation"], "child");
    assert_eq!(sub["parent"], a.to_string());
    assert_eq!(sub["lineage_root"], a.to_string());

    let files = output["files"].as_array().expect("files");
    let file = files
        .iter()
        .find(|r| r["session"] == b.to_string())
        .expect("created file");
    assert_eq!(file["change_kind"], "created");
    assert!(
        file["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("created.txt"))
    );
    runtime.shutdown().await;
}
