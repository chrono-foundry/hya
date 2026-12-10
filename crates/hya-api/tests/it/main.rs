//! Consolidated integration tests for `hya-sdk`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../../tests/fixtures/catalogs.rs"]
mod fixture_catalogs;
#[path = "../../../hya-backend/tests/it/provider_test_support.rs"]
mod provider_test_support;

use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    http::{StatusCode, Uri},
};
use futures::StreamExt;
use hya_api::sdk::{Client, ClientError, Sdk, SdkError, SessionMirror};
use hya_api::v2 as pb;
use hya_backend::bundle::BundleCatalog;
use hya_backend::engine::{AgentCatalog, AgentSpec, EventBus, RuntimeRegistry, SessionEngine};
use hya_backend::provider::ProviderRouter;
use hya_backend::server::{AppState, router};
use hya_backend::store::SessionStore;
use hya_backend::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};
use hya_native_v3_wire::domain::{AgentName, FinishReason, ModelRef};
use provider_test_support::{FakeProvider, FakeStep};

async fn serve_router(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, server)
}

async fn serve_backend() -> String {
    let provider = FakeProvider::scripted_turns(vec![vec![
        FakeStep::Text("sdk v1 hello".into()),
        FakeStep::Finish(FinishReason::Stop),
    ]]);
    let providers = Arc::new(ProviderRouter::new().with(Arc::new(provider)));
    let tools = Arc::new(ToolRegistry::default());
    let core_agents = fixture_catalogs::catalog("hya/core-agents");
    let catalog = BundleCatalog::from_prepared(core_agents.bundles()).unwrap();
    let catalog = AgentCatalog::new(Arc::new(catalog)).unwrap();
    let runtime = Arc::new(RuntimeRegistry::from_snapshot(
        tools.snapshot(),
        Arc::new(catalog),
    ));
    let (perm, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        providers,
        runtime,
        perm,
        EventBus::default(),
    );
    let app = router(
        AppState::builder(
            Arc::new(engine),
            Arc::new(AgentSpec {
                name: AgentName::new("hya-main"),
                model: ModelRef::new("fake"),
                system_prompt: "x".into(),
                workdir: std::env::temp_dir(),
                reasoning: None,
            }),
        )
        .build(),
    );
    serve_router(app).await.0
}

#[tokio::test]
async fn transport_encoding_errors_and_prompt_validation() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move |uri: Uri| {
        tx.send(uri.path().to_owned()).unwrap();
        async { axum::Json(serde_json::json!({})) }
    });
    let (base, server) = serve_router(app).await;
    let (sdk, client) = (Sdk::new(&base, ""), Client::new(&base));
    let (s, t) = ("session/a b?c#d%é", "turn/x ?#%");
    let (es, et) = ("session%2Fa%20b%3Fc%23d%25%C3%A9", "turn%2Fx%20%3F%23%25");
    let root = format!("/v2/sessions/{es}");
    macro_rules! path {
        ($call:expr, $exp:expr) => {{
            let _ = $call.await.unwrap();
            assert_eq!(rx.recv().await.unwrap(), $exp);
        }};
    }
    path!(sdk.get_session(s), root);
    path!(
        sdk.update_session(pb::UpdateSessionRequest {
            session: s.into(),
            ..Default::default()
        }),
        root
    );
    path!(
        sdk.create_turn(
            s,
            pb::create_turn_request::Kind::Prompt(pb::PromptTurn::default())
        ),
        format!("{root}/turns")
    );
    path!(
        sdk.wait_turn(s, t, Duration::from_millis(1)),
        format!("{root}/turns/{et}/wait")
    );
    path!(sdk.cancel_turn(s, t), format!("{root}/turns/{et}/cancel"));
    path!(sdk.list_messages(s), format!("{root}/messages"));
    path!(sdk.todo(s), format!("{root}/todo"));
    path!(sdk.list_events(s, 0), format!("{root}/events"));
    path!(sdk.list_raw_events(s, 0), format!("{root}/events"));
    path!(
        sdk.invoke_session_bundle_api(s, "hya/a", reqwest::Method::POST, "/x", None, None),
        format!("{root}/bundles/hya%2Fa/x")
    );
    path!(
        sdk.invoke_global_bundle_api("hya/b", reqwest::Method::GET, "/y", None, None),
        "/v2/bundles/hya%2Fb/api/y"
    );
    path!(
        client.invoke_session_bundle_api(s, "hya/b", reqwest::Method::GET, "/z", None, None),
        format!("{root}/bundles/hya%2Fb/z")
    );
    path!(
        sdk.respond_interaction(
            s,
            pb::respond_interaction_request::Response::Permission(pb::PermissionResponse::default())
        ),
        format!("/v2/interactions/{es}/respond")
    );
    path!(sdk.stream_session(s, 0), format!("{root}/events/stream"));
    path!(client.get_project(s), format!("/v2/projects/{es}"));
    server.abort();

    for body in ["", "backend stopping", "{}"] {
        let (base, srv) = serve_router(
            Router::new().fallback(move || async move { (StatusCode::SERVICE_UNAVAILABLE, body) }),
        )
        .await;
        assert!(
            matches!(Sdk::new(&base, "").get_session("x").await.unwrap_err(), SdkError::Api { code, message } if code == "503" && message.contains("503"))
        );
        assert!(
            Client::new(&base)
                .list_projects()
                .await
                .unwrap_err()
                .to_string()
                .contains("503")
        );
        assert!(
            matches!(Sdk::new(&base, "").stream_session("x", 0).await.err().unwrap(), SdkError::Http(e) if e.status() == Some(StatusCode::SERVICE_UNAVAILABLE))
        );
        srv.abort();
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (base, srv) = serve_router(Router::new().fallback(move |uri: Uri| {
        tx.send(uri.path().to_owned()).unwrap();
        async { axum::Json(serde_json::json!({"turn": {}})) }
    }))
    .await;
    assert!(
        matches!(Client::new(&base).prompt_text("t", "hi").await.unwrap_err(), ClientError::Api { code, .. } if code == "invalid_response")
    );
    assert!(
        matches!(Sdk::new(&base, "").prompt("t", "hi").await.unwrap_err(), SdkError::Api { code, .. } if code == "invalid_response")
    );
    assert_eq!(rx.try_recv().unwrap(), "/v2/sessions/t/turns");
    assert_eq!(rx.try_recv().unwrap(), "/v2/sessions/t/turns");
    assert!(rx.try_recv().is_err());
    srv.abort();
}

#[tokio::test]
async fn sdk_bootstrap_session_prompt_and_stream_mirror() {
    let base = serve_backend().await;
    let scope = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let sdk = Sdk::new(&base, &scope);
    let bs = sdk.bootstrap().await.unwrap();
    assert!(!bs.models.is_empty());
    assert_eq!(bs.location.unwrap().directory, scope);
    assert!(
        Sdk::new(&base, "")
            .bootstrap()
            .await
            .unwrap()
            .location
            .unwrap()
            .directory
            .is_empty()
    );

    let session = sdk
        .create_session(pb::CreateSessionRequest {
            agent: "hya-main".into(),
            model: "fake".into(),
            workdir: Some(scope),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut frames = sdk.stream_session(&session.id, 0).await.unwrap();
    let done = sdk.prompt(&session.id, "say hello").await.unwrap();
    assert_eq!(
        (done.state, done.finish),
        (
            pb::TurnState::Finished as i32,
            pb::FinishReason::Stop as i32
        )
    );

    let mut mirror = SessionMirror::default();
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(250), frames.next()).await {
            Ok(Some(Ok(frame))) => {
                if mirror.apply(&frame)
                    && let Ok(replay) = sdk.list_events(&session.id, mirror.last_seq).await
                {
                    for ev in replay.events {
                        mirror.apply(&pb::StreamFrame {
                            frame: Some(pb::stream_frame::Frame::Event(ev)),
                        });
                    }
                }
            }
            _ => break,
        }
    }
    let has_hello = mirror.messages().into_iter().flat_map(|m| &m.parts).any(|p| matches!(&p.kind, Some(pb::part_info::Kind::Text(t)) if t.text.contains("sdk v1 hello")));
    assert!(has_hello);
}

#[tokio::test]
async fn sdk_and_client_manage_projects_and_sessions() {
    let base = serve_backend().await;
    let (sdk, client) = (Sdk::new(&base, "/unused"), Client::new(&base));

    let p1 = sdk
        .create_project("app", vec!["/sdk/app".into(), "/sdk/docs".into()])
        .await
        .unwrap();
    assert_eq!(sdk.get_project(&p1.id).await.unwrap().name, "app");
    assert_eq!(
        sdk.resolve_project("/sdk/docs/x y")
            .await
            .unwrap()
            .map(|p| p.id),
        Some(p1.id.clone())
    );
    assert!(sdk.resolve_project("/elsewhere").await.unwrap().is_none());
    assert!(
        !sdk.ensure_project_for_path("/sdk/app/src")
            .await
            .unwrap()
            .created
    );

    let s1 = sdk
        .create_session(pb::CreateSessionRequest {
            agent: "hya-main".into(),
            model: "fake".into(),
            project_id: p1.id.clone(),
            kind: pb::SessionKind::Project as i32,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (s1.workdir.as_str(), s1.project_id.as_str()),
        ("/sdk/app", p1.id.as_str())
    );
    assert_eq!(
        sdk.list_project_sessions(&p1.id, None)
            .await
            .unwrap()
            .sessions
            .len(),
        1
    );
    assert_eq!(
        sdk.update_project(pb::UpdateProjectRequest {
            project: p1.id.clone(),
            name: Some("renamed".into()),
            roots: vec![]
        })
        .await
        .unwrap()
        .name,
        "renamed"
    );
    assert!(
        matches!(sdk.delete_project(&p1.id).await.unwrap_err(), SdkError::Api { code, .. } if code == "failed_precondition")
    );
    assert!(
        matches!(sdk.get_project("prj_missing").await.unwrap_err(), SdkError::Api { code, .. } if code == "invalid_argument")
    );

    let p2 = client
        .ensure_project_for_path("/client/repo")
        .await
        .unwrap();
    assert!(p2.created);
    let p2 = p2.project.unwrap();
    let p3 = client
        .create_project(&pb::CreateProjectRequest {
            name: "other".into(),
            roots: vec!["/client/other".into()],
        })
        .await
        .unwrap();
    assert_eq!(client.list_projects().await.unwrap().projects.len(), 3);
    assert_eq!(
        client
            .update_project(&pb::UpdateProjectRequest {
                project: p3.id.clone(),
                name: None,
                roots: vec!["/client/a".into()]
            })
            .await
            .unwrap()
            .roots,
        vec!["/client/a"]
    );
    client.delete_project(&p3.id).await.unwrap();
    assert!(
        matches!(client.get_project(&p3.id).await.unwrap_err(), ClientError::Api { code, .. } if code == "not_found")
    );
    assert_eq!(
        client
            .resolve_project("/client/repo/src")
            .await
            .unwrap()
            .project
            .map(|p| p.id),
        Some(p2.id)
    );
}
