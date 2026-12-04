//! Runtime construction through the public application API.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::{body::Body, http::Request};
use hya_backend::app::{HyaRuntime, OfflineNotice, RuntimeOptions, builtin_agent_catalog};
use std::path::PathBuf;
use tower::ServiceExt;

#[test]
fn core_catalog_starts_with_the_bare_agent() {
    let catalog = builtin_agent_catalog().expect("core agent catalog");
    assert!(catalog.bundles().bundles().is_empty());
    assert_eq!(
        catalog.default_agent_id(),
        hya_backend::engine::BARE_AGENT_ID
    );
}

#[test]
fn offline_notice_names_path_offline_mode_and_the_fix() {
    let notice = OfflineNotice {
        config_path: PathBuf::from("/home/u/.config/hya/config.toml"),
    };
    let text = notice.render();
    // (a) where the missing config is expected,
    assert!(text.contains("/home/u/.config/hya/config.toml"));
    // (b) that we are in offline/echo mode,
    assert!(text.contains("OFFLINE"));
    assert!(text.contains("echoes"));
    // (c) how to fix it.
    assert!(text.contains("hya auth login"));
    assert!(text.contains("docs/configuration.md"));
}

#[tokio::test]
async fn hya_runtime_starts_and_shuts_down_an_offline_server() {
    hya_bundle::prepare::install_source_preparer();
    let mut runtime = HyaRuntime::start(RuntimeOptions {
        model: None,
        db: String::new(),
        yolo: false,
        default_agent: None,
        force_offline: true,
    })
    .await
    .unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &runtime.engine(),
        &runtime.app_state().engine
    ));
    let response = runtime
        .router()
        .clone()
        .oneshot(Request::get("/v2/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let state = runtime.app_state();
    let store = state.engine.store();
    let owner = hya_native_v3_wire::domain::OwnerRunId::new();
    assert!(matches!(
        store.claim_runtime_owner(owner),
        Err(hya_store::StoreError::RuntimeOwnerBusy)
    ));
    runtime.shutdown().await.unwrap();
    assert_eq!(
        state.streams().reason(),
        Some(hya_backend::server::ShutdownReason::Stop)
    );
    store.claim_runtime_owner(owner).unwrap();
    store.release_runtime_owner(owner).unwrap();
}
