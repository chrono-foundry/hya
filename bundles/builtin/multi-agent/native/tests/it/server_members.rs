//! A member session over the public HTTP and gRPC surfaces: client turns
//! and session mutations are refused (members are steered with mail), a fork
//! is an independent root, and deleting a member is refused while deleting
//! the root ends the team; `/archive` and `/steer` refuse a session that is
//! no member the same way over both transports.
//!
//! Moved from `crates/hya-server/tests/it/v2_providers_and_agents.rs`
//! (`member_turns_mutations_and_mail_steering_refused_over_http_and_grpc`,
//! `member_fork_copies_snapshot_without_mutating_source`) and
//! `crates/hya-server/tests/it/v2_streaming_and_shutdown.rs`
//! (`delete_session_enforces_team_ownership_and_joins_live_episodes`), where
//! the members were registered on the core supervisor, and
//! `crates/hya-server/tests/it/v2_grpc_parity.rs`
//! (`subagent_control_refusals_match_over_http_and_grpc`), which served
//! `/archive` and `/steer` from the core adapters.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use hya_api::v2 as pb;
use hya_proto::SessionId;
use hya_server::{AppState, V2Grpc, router};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::support::active_members;
use crate::support::lifecycle::{Gate, Harness, Round, output};

async fn call(app: &axum::Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn state(h: &Harness) -> AppState {
    AppState::new(h.engine.clone(), Arc::new(h.agent.clone()))
}

fn refused_as_member((status, body): &(StatusCode, Value)) {
    assert_eq!(
        (*status, &body["error"]["code"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_argument")),
        "{body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("steer this subagent with mail"),
        "{body}"
    );
}

#[tokio::test]
async fn member_turns_and_mutations_are_refused_over_http_and_grpc() {
    use pb::turn_server::Turn as _;
    let mut h = Harness::with_bundles(&["hya/workflow"]).await;
    let (child, handle) = h.spawn(vec![Round::unfinished("worker idle")]).await;
    h.idle(child, &handle).await;
    let state = state(&h);
    let app = router(state.clone());
    let grpc = V2Grpc::new(state.clone());
    let turn_bodies = [
        json!({"prompt": {"text": "no"}}),
        json!({"command": {"command": "custom", "text": "no", "model": "other"}}),
        json!({"command": {"command": "workflow", "arguments": "invalid-operation", "model": "other"}}),
        json!({"shell": {"command": "echo no"}}),
    ];
    for archived in [false, true] {
        if archived {
            output(&h.tool("archive", json!({"target": handle})).await);
            h.archived(&handle).await;
        }
        let before = h.engine.replay(child).await.unwrap().len();
        for body in &turn_bodies {
            refused_as_member(
                &call(
                    &app,
                    Method::POST,
                    &format!("/v2/sessions/{child}/turns"),
                    body.clone(),
                )
                .await,
            );
            let mut request: pb::CreateTurnRequest = serde_json::from_value(body.clone()).unwrap();
            request.session = child.to_string();
            let error = grpc
                .create_turn(tonic::Request::new(request))
                .await
                .unwrap_err();
            assert!(
                error.code() == tonic::Code::InvalidArgument
                    && error.message().contains("steer this subagent with mail"),
                "{error:?}"
            );
        }
        for patch in [
            json!({"model": "other", "title": "no"}),
            json!({"agent": "other", "title": "no"}),
        ] {
            refused_as_member(
                &call(&app, Method::PATCH, &format!("/v2/sessions/{child}"), patch).await,
            );
        }
        for undo in [false, true] {
            let (status, body) = call(
                &app,
                Method::POST,
                &format!("/v2/sessions/{child}/revert"),
                json!({"undo": undo}),
            )
            .await;
            assert_eq!(
                (status, &body["error"]["code"]),
                (StatusCode::BAD_REQUEST, &json!("invalid_argument")),
                "{body}"
            );
        }
        assert_eq!(h.engine.replay(child).await.unwrap().len(), before);
    }
    h.shutdown().await;
}

#[tokio::test]
async fn member_fork_is_an_independent_root_and_leaves_the_member_unchanged() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("worker idle")]).await;
    h.idle(child, &handle).await;
    let app = router(state(&h));
    for archived in [false, true] {
        if archived {
            output(&h.tool("archive", json!({"target": handle})).await);
            h.archived(&handle).await;
        }
        let before = h.engine.replay(child).await.unwrap().len();
        let (status, body) = call(
            &app,
            Method::POST,
            &format!("/v2/sessions/{child}/fork"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let fork: SessionId = body["session"]["id"].as_str().unwrap().parse().unwrap();
        assert!(
            h.engine
                .read_projection(fork)
                .await
                .unwrap()
                .session
                .parent
                .is_none()
        );
        h.engine
            .admit_user_prompt(fork, "independent root".into())
            .await
            .unwrap();
        assert_eq!(h.engine.replay(child).await.unwrap().len(), before);
    }
    h.shutdown().await;
}

async fn public_delete(state: AppState, session: SessionId, grpc: bool) -> Result<(), String> {
    if grpc {
        pb::session_server::Session::delete_session(
            &V2Grpc::new(state),
            tonic::Request::new(pb::DeleteSessionRequest {
                session: session.to_string(),
            }),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
            error.message().to_owned()
        })
    } else {
        let (status, body) = call(
            &router(state),
            Method::DELETE,
            &format!("/v2/sessions/{session}"),
            json!({}),
        )
        .await;
        if status == StatusCode::OK {
            Ok(())
        } else {
            assert_eq!(
                (status, &body["error"]["code"]),
                (StatusCode::BAD_REQUEST, &json!("invalid_argument")),
                "{body}"
            );
            Err(body["error"]["message"].as_str().unwrap().to_owned())
        }
    }
}

/// Deleting a member (live or archived) is refused and changes nothing;
/// deleting the root ends the live members' turns, releases their claims and
/// deletes the whole tree.
#[tokio::test]
async fn deleting_a_member_is_refused_and_deleting_the_root_ends_the_team() {
    for (grpc, archived) in [(false, false), (true, true)] {
        let mut h = Harness::new().await;
        let (child_gate, leaf_gate) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let leaf = h.provider.script(vec![
            Round::text("leaf work").stream_gated(leaf_gate.clone()),
        ]);
        let (child, handle) = h
            .spawn(vec![
                Round::tool(
                    "task",
                    json!({"description": "leaf", "prompt": leaf, "model": "fake"}),
                ),
                Round::text("child work").stream_gated(child_gate.clone()),
            ])
            .await;
        leaf_gate.arrived().await;
        child_gate.arrived().await;
        let grandchild = crate::support::members(&h.engine.read_projection(child).await.unwrap())
            .pop()
            .unwrap()
            .child
            .unwrap();
        if archived {
            output(&h.tool("archive", json!({"target": handle})).await);
            h.archived(&handle).await;
        }
        let refused = public_delete(state(&h), child, grpc).await.unwrap_err();
        assert!(
            refused.contains("archive the subagent or delete the root"),
            "{refused}"
        );
        for session in [child, grandchild] {
            assert!(h.engine.store().session_exists(session).await.unwrap());
        }
        let team = crate::support::team(&h.engine.read_projection(h.root).await.unwrap());
        if archived {
            assert_eq!(team.archived[&handle].session, child);
        } else {
            assert_eq!(team.roster[&handle].session, child);
            assert!(h.engine.turn_active(child) && h.engine.turn_active(grandchild));
        }

        public_delete(state(&h), h.root, grpc).await.unwrap();
        assert!(!h.engine.turn_active(child) && !h.engine.turn_active(grandchild));
        assert!(active_members(h.engine.store()).await.is_empty());
        for session in [h.root, child, grandchild] {
            assert!(!h.engine.store().session_exists(session).await.unwrap());
            assert!(h.engine.replay(session).await.unwrap().is_empty());
        }
        child_gate.release();
        leaf_gate.release();
        h.shutdown().await;
    }
}

#[tokio::test]
async fn archive_and_steer_refuse_non_members_alike_over_http_and_grpc() {
    use pb::bundle_api_server::BundleApi as _;
    let h = Harness::new().await;
    let state = state(&h);
    let app = router(state.clone());
    let grpc = V2Grpc::new(state);
    let stranger = h
        .engine
        .create(hya_engine::CreateSession {
            parent: Some(h.root),
            agent: h.agent.name.clone(),
            model: h.agent.model.clone(),
            workdir: h.dir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap();
    for (session, path, body) in [
        (h.root, "/archive", json!({})),
        (h.root, "/steer", json!({"text": "hello"})),
        (stranger, "/archive", json!({})),
        (stranger, "/steer", json!({"text": "hello"})),
    ] {
        let http = call(
            &app,
            Method::POST,
            &format!("/v2/sessions/{session}/bundles/hya%2Fmulti-agent{path}"),
            body.clone(),
        )
        .await;
        assert!(http.0.is_client_error(), "{path} on {session}: {http:?}");
        if session == h.root {
            assert_eq!(http.0, StatusCode::BAD_REQUEST);
            assert!(
                http.1["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("not a subagent"),
                "{http:?}"
            );
        }
        let reply = grpc
            .invoke_session_bundle_api(tonic::Request::new(pb::InvokeSessionBundleApiRequest {
                session: session.to_string(),
                bundle: "hya/multi-agent".into(),
                method: "POST".into(),
                path: path.into(),
                query: Default::default(),
                body: Some(serde_json::from_value(body).unwrap()),
            }))
            .await
            .unwrap()
            .into_inner();
        let grpc_body = serde_json::to_value(reply.body.unwrap()).unwrap();
        assert_eq!(
            (reply.status, grpc_body),
            (u32::from(http.0.as_u16()), http.1)
        );
    }
}

/// Gap 12 (row 167, `mail_errors_share_http_and_grpc_client_codes`) + C1 server
/// verification: Mail (`hya/agent-channels`) and member (`hya/multi-agent`)
/// BundleApi error routes return identical status codes and structured JSON
/// error bodies over HTTP and gRPC, AND `Turn.CreateTurn` over gRPC carries
/// `x-hya-error-code: session_busy` metadata when a turn is active.
#[tokio::test]
async fn mail_and_member_bundle_api_errors_and_session_busy_match_over_http_and_grpc() {
    use pb::bundle_api_server::BundleApi as _;
    use pb::turn_server::Turn as _;

    let mut h = Harness::new().await;
    let state = state(&h);
    let app = router(state.clone());
    let grpc = V2Grpc::new(state);
    let (child_a, _handle_a) = h.spawn(vec![Round::unfinished("a idle")]).await;
    let (_child_b, handle_b) = h.spawn(vec![Round::unfinished("b idle")]).await;
    let outsider = h
        .engine
        .create(hya_engine::CreateSession {
            parent: Some(h.root),
            agent: hya_proto::AgentName::new("hya-scout"),
            model: h.agent.model.clone(),
            workdir: h.dir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap();

    // 1. Mail (`hya/agent-channels`) and member (`hya/multi-agent`) BundleApi error parity.
    let cases = [
        // Unregistered sender cannot post mail (400 invalid_argument)
        (
            outsider,
            "hya/agent-channels",
            "POST",
            "/send",
            json!({"to": handle_b, "body": "hello"}),
            400_u16,
            Some("invalid_argument"),
        ),
        // Non-member sibling trying to DM another sibling (400 invalid_argument on /send)
        (
            child_a,
            "hya/agent-channels",
            "POST",
            "/send",
            json!({"to": handle_b, "body": "cross-sibling"}),
            400_u16,
            Some("invalid_argument"),
        ),
        // Unknown channel history read (404)
        (
            h.root,
            "hya/agent-channels",
            "GET",
            "/channels/DM-doesnotexist/messages",
            json!(null),
            404_u16,
            None,
        ),
        // Spoofed caller on `/members/spawn` (403 permission_denied)
        (
            outsider,
            "hya/multi-agent",
            "POST",
            "/members/spawn",
            json!({"caller": "hya-main", "agent": "hya-task", "label": "spoof"}),
            403_u16,
            Some("permission_denied"),
        ),
        // Unknown root-activity lease release (404 not_found)
        (
            h.root,
            "hya/multi-agent",
            "DELETE",
            "/members/root-activity/nonexistent-lease",
            json!(null),
            404_u16,
            Some("not_found"),
        ),
    ];

    for (session, bundle, method, path, body, expected_status, expected_code) in cases {
        let encoded_bundle = bundle.replace('/', "%2F");
        let http_method = match method {
            "GET" => Method::GET,
            "DELETE" => Method::DELETE,
            _ => Method::POST,
        };
        let http = call(
            &app,
            http_method,
            &format!("/v2/sessions/{session}/bundles/{encoded_bundle}{path}"),
            if body.is_null() {
                json!({})
            } else {
                body.clone()
            },
        )
        .await;
        assert_eq!(
            http.0.as_u16(),
            expected_status,
            "{bundle} {method} {path}: {http:?}"
        );
        if let Some(code) = expected_code {
            assert_eq!(
                http.1["error"]["code"], code,
                "{bundle} {method} {path}: {http:?}"
            );
        } else {
            assert!(
                http.1["error"].is_string(),
                "{bundle} {method} {path}: {http:?}"
            );
        }

        let grpc_body_field = if body.is_null() {
            None
        } else {
            Some(serde_json::from_value(body).unwrap())
        };
        let reply = grpc
            .invoke_session_bundle_api(tonic::Request::new(pb::InvokeSessionBundleApiRequest {
                session: session.to_string(),
                bundle: bundle.into(),
                method: method.into(),
                path: path.into(),
                query: Default::default(),
                body: grpc_body_field,
            }))
            .await
            .unwrap()
            .into_inner();
        let grpc_json = serde_json::to_value(reply.body.unwrap()).unwrap();
        assert_eq!(
            (reply.status, grpc_json),
            (u32::from(http.0.as_u16()), http.1),
            "HTTP/gRPC mismatch on {bundle} {method} {path}"
        );
    }

    // 2. C1: Direct gRPC `Turn.CreateTurn` while a turn holds the lease returns
    // `Code::FailedPrecondition` WITH `x-hya-error-code: session_busy` metadata.
    let held_lease = h.engine.try_begin_turn(h.root).unwrap();
    let status = grpc
        .create_turn(tonic::Request::new(pb::CreateTurnRequest {
            session: h.root.to_string(),
            kind: Some(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
                text: "must see session_busy".into(),
                attachments: Vec::new(),
            })),
        }))
        .await
        .unwrap_err();
    drop(held_lease);
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status
            .metadata()
            .get("x-hya-error-code")
            .and_then(|v| v.to_str().ok()),
        Some("session_busy"),
        "gRPC status must carry x-hya-error-code: session_busy, got metadata: {:?}",
        status.metadata()
    );
    h.shutdown().await;
}
