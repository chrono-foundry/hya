//! Kept in its own test process because the serialization counter is global.

#![allow(clippy::unwrap_used)]

#[path = "it/engine/support/mod.rs"]
mod support;

use std::sync::Arc;

use hya_native_v3_wire::domain::{FinishReason, bench::phase};
use hya_provider::ProviderRouter;
use hya_provider_test_support::oauth_round_retry_route;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn serializes_once_across_oauth_and_engine_round_retries() {
    let (route, requests) = oauth_round_retry_route("fixture").await;
    let router = Arc::new(ProviderRouter::new().with_http(Arc::new(route)));
    let engine = support::engine_with_router_and_runtime(
        router,
        support::builtin_test_runtime(),
        Default::default(),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().to_str().unwrap();
    let session = support::create_root_session(&engine, "build", "fixture", dir.path()).await;
    let agent = support::agent_spec("build", "fixture", workdir);
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();

    let counter = phase::WIRE_BODY_SERIALIZATIONS;
    phase::set_enabled(true);
    let before = phase::counters()[counter];
    let result = engine
        .run_turn(session, &agent, CancellationToken::new())
        .await;
    phase::set_enabled(false);
    assert_eq!(result.unwrap(), FinishReason::Stop);
    assert_eq!(phase::counters()[counter] - before, 1);

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(!requests[0].body.is_empty());
    for (request, token) in requests.iter().zip(["stale", "fresh", "fresh"]) {
        assert_eq!(request.body, requests[0].body);
        assert!(
            request
                .headers
                .lines()
                .any(|line| line == format!("authorization: Bearer {token}"))
        );
        assert!(
            request
                .headers
                .lines()
                .any(|line| line == "content-type: application/json")
        );
    }
}
