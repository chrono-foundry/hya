//! Public session roots contract over HTTP and gRPC.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use futures::future::BoxFuture;
use hya_api::v2 as pb;
use hya_backend::core_kernel::CoreError;
use hya_backend::engine::{RuntimeCatalogRefresh, RuntimeRegistry};
use hya_backend::server::router;
use serde_json::json;

use super::harness::{
    TextProvider, assert_bad, grpc_channel, ok_get, ok_patch, ok_post, patch, post, state_of,
    state_with_provider,
};

struct RejectRoot(PathBuf);

impl RuntimeCatalogRefresh for RejectRoot {
    fn refresh_if_changed<'a>(
        &'a self,
        _: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn validate_additional_root_trust(&self, root: &Path) -> Result<(), CoreError> {
        if root == self.0 {
            return Err(CoreError::Invalid("blocked by test trust policy".into()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn session_roots_http_and_grpc_preserve_reject_and_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let workdir = dir.join("workdir");
    let root = dir.join("root");
    let blocked = dir.join("blocked");
    for path in [&workdir, &root, &blocked] {
        std::fs::create_dir(path).unwrap();
    }
    let base = state_with_provider(TextProvider).await.build();
    let engine = Arc::new(
        (*base.engine)
            .clone()
            .with_catalog_refresh(Arc::new(RejectRoot(blocked.clone()))),
    );
    let state = state_of(Arc::clone(&engine), &workdir).build();
    let app = router(state.clone());
    let mut grpc = pb::session_client::SessionClient::new(grpc_channel(state).await);

    let projects_before = ok_get(&app, "/v2/projects").await;
    assert_bad(
        post(
            &app,
            "/v2/sessions",
            json!({"workdir": workdir, "additionalRoots": ["relative"]}),
        )
        .await,
    );
    let (status, error) = post(
        &app,
        "/v2/sessions",
        json!({"workdir": workdir, "additionalRoots": [blocked]}),
    )
    .await;
    assert!(status.is_client_error(), "{status} {error}");
    assert_eq!(error["error"]["code"], "project_untrusted");
    let empty = grpc
        .list_sessions(pb::ListSessionsRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert!(empty.sessions.is_empty());
    assert_eq!(ok_get(&app, "/v2/projects").await, projects_before);

    let created = ok_post(
        &app,
        "/v2/sessions",
        json!({"workdir": workdir, "additionalRoots": [root, root]}),
    )
    .await;
    let sid = created["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["session"]["additionalRoots"], json!([root]));
    let uri = format!("/v2/sessions/{sid}");
    let unchanged = grpc
        .update_session(pb::UpdateSessionRequest {
            session: sid.clone(),
            title: Some("kept".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(unchanged.additional_roots, [root.to_str().unwrap()]);

    let id = sid.parse().unwrap();
    let before = engine.replay(id).await.unwrap().len();
    assert_bad(
        patch(
            &app,
            &uri,
            json!({"title": "invalid", "additionalRoots": {"roots": ["relative"]}}),
        )
        .await,
    );
    let (status, error) = patch(
        &app,
        &uri,
        json!({"title": "invalid", "additionalRoots": {"roots": [blocked]}}),
    )
    .await;
    assert!(status.is_client_error(), "{status} {error}");
    assert_eq!(error["error"]["code"], "project_untrusted");
    assert_eq!(engine.replay(id).await.unwrap().len(), before);
    assert_eq!(ok_get(&app, &uri).await["title"], "kept");

    let cleared = grpc
        .update_session(pb::UpdateSessionRequest {
            session: sid.clone(),
            additional_roots: Some(pb::AdditionalRoots::default()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(cleared.additional_roots.is_empty());
    let added = ok_patch(&app, &uri, json!({"additionalRoots": {"roots": [root]}})).await;
    assert_eq!(added["additionalRoots"], json!([root]));
    let (status, listed) = super::harness::get_json(&app, "/v2/sessions").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["sessions"][0]["additionalRoots"], json!([root]));
}
