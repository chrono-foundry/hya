//! `hya/coding-extras`' `project_activity` tool over the app host: the
//! session store's `project_changes` read, `session_metadata`, and turn
//! status, through the runtime `build_session_engine` composes. Its own
//! process, because it points `HOME` at a scratch directory.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_app::{InvocationPolicy, build_session_engine, config::EngineSettings, open_store};
use hya_engine::{AgentSpec, CreateSession};
use hya_proto::{
    AgentName, Event, FileChange, FileState, MessageId, ModelRef, ProjectId, SessionId, SessionKind,
};
use hya_provider::{FakeProvider, ProviderRouter};
use hya_tool::{PermissionPlane, PermissionRules, ToolCtx};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn project_activity_lists_project_peer_child_and_created_file_but_not_outsider_or_self() {
    let scratch = std::env::temp_dir().join(format!("hya-project-activity-{}", std::process::id()));
    let (home, root, outsider_root) = (scratch.join("home"), scratch.join("p"), scratch.join("q"));
    for dir in [&home, &root, &outsider_root] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // SAFETY: the only test in this process, set before any thread reads them.
    unsafe {
        for key in ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
            std::env::set_var(key, &home);
        }
    }

    let store = open_store("").await.unwrap();
    let project = |name: &'static str, dir: &std::path::Path| {
        let store = store.clone();
        let dir = dir.to_string_lossy().into_owned();
        async move { store.create_project(name, &[dir]).await.unwrap().id }
    };
    let (p, q) = (
        project("P", &root).await,
        project("Q", &outsider_root).await,
    );
    let agent = AgentSpec {
        name: AgentName::new("hya-main"),
        model: ModelRef::new("fake/model"),
        system_prompt: String::new(),
        workdir: root.clone(),
        reasoning: None,
    };
    let mut built = build_session_engine(
        store.clone(),
        ProviderRouter::new().with(Arc::new(FakeProvider::scripted(vec![]))),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (InvocationPolicy::default(), EngineSettings::default()),
    )
    .await
    .unwrap();
    let engine = built.engine();
    let create = |parent: Option<SessionId>, dir: &std::path::Path, project: ProjectId| {
        engine.create(CreateSession {
            parent,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: dir.to_string_lossy().into_owned(),
            project: Some(project),
            kind: SessionKind::Project,
        })
    };
    let a = create(None, &root, p).await.unwrap();
    let b = create(None, &root, p).await.unwrap();
    let child = create(Some(a), &root, p).await.unwrap();
    let outsider = create(None, &outsider_root, q).await.unwrap();
    let created = root.join("created.txt").to_string_lossy().into_owned();
    for (session, path) in [(b, created.clone()), (outsider, "elsewhere.txt".into())] {
        store
            .append_event(
                session,
                &Event::FilesChanged {
                    session,
                    message: MessageId::new(),
                    call: None,
                    files: vec![FileChange {
                        path,
                        before: FileState::Absent,
                        observed: false,
                    }],
                },
            )
            .await
            .unwrap();
    }

    let tool = engine
        .bind_runtime(&root)
        .unwrap()
        .resolve_tool("project_activity")
        .expect("hya/coding-extras registers project_activity")
        .tool;
    let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
    let mut ctx = ToolCtx::new(root.clone(), permission, CancellationToken::new());
    ctx.session = Some(a);
    let output = tool.execute(&ctx, json!({})).await.unwrap();

    let sessions = output["sessions"].as_array().expect("sessions");
    let row = |id: SessionId| sessions.iter().find(|row| row["id"] == id.to_string());
    let peer = row(b).expect("peer B");
    assert_eq!(peer["relation"], "unrelated");
    assert_eq!(peer["status"], "idle");
    assert_eq!(peer["lineage_root"], b.to_string());
    assert_eq!(peer["agent"], "hya-main");
    let sub = row(child).expect("child of A");
    assert_eq!(sub["relation"], "child");
    assert_eq!(sub["parent"], a.to_string());
    assert_eq!(sub["lineage_root"], a.to_string());
    assert!(row(a).is_none(), "the caller is excluded");
    assert!(row(outsider).is_none(), "another Project is excluded");

    let files: Vec<&Value> = output["files"].as_array().expect("files").iter().collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0]["session"], b.to_string());
    assert_eq!(files[0]["path"], created);
    assert_eq!(files[0]["change_kind"], "created");

    drop((tool, engine));
    built.shutdown().await.unwrap();
    std::fs::remove_dir_all(&scratch).unwrap();
}
