//! Regression tests verifying:
//! 1. Skill-agnostic session catalog, bus, bundle API, and catalog endpoints perform zero
//!    `discover_skills` scans, while local and remote `hydrate_tui` each perform exactly one.
//! 2. Session-scoped HTTP and gRPC bundle API calls (legacy and logical) admit session scope
//!    work once per request rather than twice.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::journal::Journal;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::future::BoxFuture;
use hya_api::v2 as pb;
use hya_domain::domain::{AgentName, ModelRef, SessionKind};
use hya_engine::core_kernel::CoreError;
use hya_engine::engine::{
    AgentCatalog, AgentSpec, ApiMethod, BundleApiCall, BundleApiError, CatalogScope, EventBus,
    RuntimeCatalogRefresh, RuntimeRegistry, SessionEngine,
};
use hya_engine::permission::{PermissionPlane, PermissionPolicy};
use hya_server::server::{AppState, V2Grpc, router};
use hya_tool_runtime::tool::{SkillCatalogEntry, SkillCatalogOrigin, SkillDiscovery, ToolRegistry};
use serde_json::json;
use tower::ServiceExt as _;

static SKILL_SCANS: AtomicUsize = AtomicUsize::new(0);

fn counting_discover_skills(dir: Option<&Path>, _roots: &[PathBuf]) -> SkillDiscovery {
    SKILL_SCANS.fetch_add(1, Ordering::SeqCst);
    let mut found = SkillDiscovery::default();
    if let Some(dir) = dir {
        found.skills.push(SkillCatalogEntry {
            name: "fixture-skill".into(),
            description: "fixture".into(),
            content: "body".into(),
            allowed_tools: vec![],
            model: None,
            path: dir.join("SKILL.md"),
            dir: dir.to_path_buf(),
            origin: SkillCatalogOrigin::Filesystem,
            disable_model_invocation: false,
        });
    }
    found
}

#[derive(Default)]
struct CountingRefresh {
    scope_refreshes: AtomicUsize,
}

impl RuntimeCatalogRefresh for CountingRefresh {
    fn refresh_if_changed<'a>(
        &'a self,
        _: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn refresh_scope<'a>(
        &'a self,
        _: &'a RuntimeRegistry,
        _: &'a CatalogScope,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        self.scope_refreshes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(false) })
    }

    fn enforces_project_trust(&self) -> bool {
        false
    }
}

async fn test_server(
    refresh: Arc<CountingRefresh>,
) -> anyhow::Result<(AppState, hya_domain::domain::SessionId, tempfile::TempDir)> {
    let tmp = tempfile::tempdir()?;
    let registry = Arc::new(
        RuntimeRegistry::new(
            ToolRegistry::default(),
            Arc::new(AgentCatalog::new(Arc::new(Default::default()))?),
        )
        .with_skill_discovery(counting_discover_skills, Vec::new),
    );
    let store = Journal::default();
    let (permissions, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let (provider_router, _) = hya_app::app::offline_router(None);
    let engine = Arc::new(
        SessionEngine::new(
            store.clone(),
            Arc::new(provider_router),
            registry,
            permissions,
            EventBus::new(64),
        )
        .with_catalog_refresh(refresh),
    );
    let sid = engine
        .create(hya_engine::engine::CreateSession {
            parent: None,
            agent: AgentName::new("main"),
            model: ModelRef::new("openai/gpt-4o"),
            workdir: tmp.path().to_string_lossy().into_owned(),
            additional_roots: vec![],
            project: None,
            kind: SessionKind::Project,
        })
        .await?;
    let agent = Arc::new(AgentSpec {
        name: AgentName::new("main"),
        model: ModelRef::new("openai/gpt-4o"),
        system_prompt: String::new(),
        workdir: tmp.path().to_path_buf(),
        reasoning: None,
    });
    let state = AppState::builder(store, engine, agent).build();
    Ok((state, sid, tmp))
}

#[tokio::test]
async fn skill_agnostic_paths_skip_skill_scans_and_session_bundle_apis_bind_once()
-> anyhow::Result<()> {
    let refresh = Arc::new(CountingRefresh::default());
    let (state, sid, tmp) = test_server(refresh.clone()).await?;

    // Reset counters after setup.
    SKILL_SCANS.store(0, Ordering::SeqCst);
    refresh.scope_refreshes.store(0, Ordering::SeqCst);

    // 1. acquire_session_catalog: 0 skill scans.
    let _ = state.engine.acquire_session_catalog(sid).await?;
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);

    // 2. admit_session_scope_work: 0 skill scans.
    let lease = state.engine.admit_session_scope_work(sid).await?;
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);
    // A session lease is not interchangeable with another session or a global call.
    for session in [None, Some(hya_domain::domain::SessionId::new())] {
        let call = BundleApiCall {
            bundle: "test/ping".into(),
            method: ApiMethod::Get,
            session,
            path: "/ping".into(),
            query: BTreeMap::new(),
            body: serde_json::Value::Null,
        };
        let result = state
            .engine
            .invoke_bundle_api_with_lease(call, &lease)
            .await;
        assert!(matches!(result, Err(BundleApiError::BadRequest(_))));
    }
    drop(lease);

    // 3. ScopedTable::new via GET /v2/bus/mounts?session={sid}: 0 skill scans.
    let req = Request::get(format!("/v2/bus/mounts?session={sid}"))
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);

    // 4. list_bundles via GET /v2/bundles?session={sid}: 0 skill scans.
    let req = Request::get(format!("/v2/bundles?session={sid}"))
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);

    // 5. list_tools via GET /v2/tools?session={sid}: 0 skill scans.
    let req = Request::get(format!("/v2/tools?session={sid}"))
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);

    // 6. Direct engine invoke_bundle_api: 0 skill scans, 1 scope bind.
    refresh.scope_refreshes.store(0, Ordering::SeqCst);
    let res = state
        .engine
        .invoke_bundle_api(BundleApiCall {
            bundle: "test/ping".into(),
            method: ApiMethod::Get,
            session: Some(sid),
            path: "/ping".into(),
            query: BTreeMap::new(),
            body: serde_json::Value::Null,
        })
        .await;
    assert!(matches!(res, Err(BundleApiError::NotFound { .. })));
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);
    assert_eq!(refresh.scope_refreshes.load(Ordering::SeqCst), 1);

    // A pending or malformed body must not admit session work on either HTTP route.
    for path in ["bundles/test%2Fping/ping", "bus/apis/ping/ping"] {
        refresh.scope_refreshes.store(0, Ordering::SeqCst);
        let engine = state.engine.clone();
        let body = Body::from_stream(futures::stream::once(async move {
            assert!(!engine.has_active_service_work(sid));
            assert!(!engine.cancel_service_work(sid).await);
            Ok::<_, std::io::Error>("{")
        }));
        let req = Request::post(format!("/v2/sessions/{sid}/{path}"))
            .header("host", "localhost")
            .body(body)?;
        let res = router(state.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(refresh.scope_refreshes.load(Ordering::SeqCst), 0);
    }

    // 7. Session HTTP legacy bundle API: 0 skill scans, 1 scope bind (not 2!).
    refresh.scope_refreshes.store(0, Ordering::SeqCst);
    let req = Request::get(format!("/v2/sessions/{sid}/bundles/test%2Fping/ping"))
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);
    assert_eq!(
        refresh.scope_refreshes.load(Ordering::SeqCst),
        1,
        "legacy HTTP session bundle API must bind once per request"
    );

    // 8. Session HTTP logical API: 0 skill scans, 1 scope bind (not 2!).
    refresh.scope_refreshes.store(0, Ordering::SeqCst);
    let req = Request::get(format!("/v2/sessions/{sid}/bus/apis/ping/ping"))
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);
    assert_eq!(
        refresh.scope_refreshes.load(Ordering::SeqCst),
        1,
        "logical HTTP session API must bind once per request"
    );

    // 9. Session gRPC legacy bundle API: 0 skill scans, 1 scope bind (not 2!).
    refresh.scope_refreshes.store(0, Ordering::SeqCst);
    let mut bundle_grpc = pb::bundle_api_client::BundleApiClient::new(V2Grpc::new(state.clone()));
    let err = bundle_grpc
        .invoke_session_bundle_api(pb::InvokeSessionBundleApiRequest {
            session: sid.to_string(),
            bundle: "test/ping".into(),
            method: "GET".into(),
            path: "/ping".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::NotFound);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);
    assert_eq!(
        refresh.scope_refreshes.load(Ordering::SeqCst),
        1,
        "legacy gRPC session bundle API must bind once per request"
    );

    // 10. Session gRPC logical API: 0 skill scans, 1 scope bind (not 2!).
    refresh.scope_refreshes.store(0, Ordering::SeqCst);
    let mut bus_grpc = pb::bus_client::BusClient::new(V2Grpc::new(state.clone()));
    let err = bus_grpc
        .invoke_session_logical_api(pb::InvokeSessionLogicalApiRequest {
            session: sid.to_string(),
            service: "ping".into(),
            method: "GET".into(),
            path: "/ping".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::NotFound);
    assert_eq!(SKILL_SCANS.load(Ordering::SeqCst), 0);
    assert_eq!(
        refresh.scope_refreshes.load(Ordering::SeqCst),
        1,
        "logical gRPC session API must bind once per request"
    );

    // 11. Local hydrate_tui: 1 skill scan (not 2+).
    SKILL_SCANS.store(0, Ordering::SeqCst);
    let body = json!({
        "directory": tmp.path().to_string_lossy(),
        "remote": false,
        "ensureProject": false,
    })
    .to_string();
    let req = Request::post("/v2/tui-hydrate")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body))?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        SKILL_SCANS.load(Ordering::SeqCst),
        1,
        "local hydrate_tui must run exactly one skill scan"
    );

    // 12. Remote hydrate_tui: 1 skill scan (not 4+) and 1 scope bind.
    SKILL_SCANS.store(0, Ordering::SeqCst);
    refresh.scope_refreshes.store(0, Ordering::SeqCst);
    let body = json!({
        "directory": "",
        "remote": true,
        "ensureProject": false,
    })
    .to_string();
    let req = Request::post("/v2/tui-hydrate")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body))?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        SKILL_SCANS.load(Ordering::SeqCst),
        1,
        "remote hydrate_tui must run exactly one skill scan"
    );
    assert_eq!(
        refresh.scope_refreshes.load(Ordering::SeqCst),
        2,
        "remote hydrate_tui must bind once for cached catalog and once for skills"
    );

    // 13. Skill-reading callers (GET /v2/skills for directory and session) still discover skills.
    SKILL_SCANS.store(0, Ordering::SeqCst);
    let req = Request::get(format!("/v2/skills?session={sid}"))
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        SKILL_SCANS.load(Ordering::SeqCst) >= 1,
        "session skill listing must still discover skills"
    );

    SKILL_SCANS.store(0, Ordering::SeqCst);
    let req = Request::get(format!(
        "/v2/skills?directory={}",
        tmp.path().to_string_lossy()
    ))
    .header("host", "localhost")
    .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        SKILL_SCANS.load(Ordering::SeqCst) >= 1,
        "directory skill listing must still discover skills"
    );

    Ok(())
}
