#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::engine::{AgentSpec, CreateSession, EventBus, SessionEngine};
use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::effects::{EffectClass, Exclusivity, ToolCallEffects};
use crate::tool::{
    PermissionModel, PermissionPolicy, PermissionRuleSpec, PermissionRules, Tool, ToolCtx,
    ToolError, ToolPermission, ToolRegistry,
};
use axum::{body::Body, http::Request};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{AgentName, Event, ModelRef, SessionKind, ToolName, ToolSchema};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::*;

mod wire_tests;

struct Probe(Option<Arc<Notify>>);

impl Tool for Probe {
    fn name(&self) -> &str {
        "probe"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("probe"),
            description: "record successful execution".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }

    fn execute<'a>(
        &'a self,
        _: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            if input["command"] == "ready barrier" {
                self.0.as_ref().unwrap().notified().await;
            }
            Ok(input)
        })
    }
}

async fn fixture(
    commands: Vec<String>,
    mode: PermissionModel,
    block: Option<Arc<Notify>>,
) -> (
    crate::server::AppState,
    Arc<SessionEngine>,
    AgentSpec,
    SessionId,
) {
    let calls = commands
        .into_iter()
        .map(|command| FakeStep::ToolCall {
            name: "probe".into(),
            input: json!({"command":command}),
        })
        .collect();
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane.with_policy(
        PermissionPolicy::compile(PermissionRuleSpec {
            default_mode: mode,
            allow: vec!["Bash(ready *)".into()],
            ..Default::default()
        })
        .unwrap(),
    );
    approval_fixture(
        vec![calls, vec![FakeStep::Text("done".into())]],
        plane,
        asks,
        block,
    )
    .await
}

async fn approval_fixture(
    rounds: Vec<Vec<FakeStep>>,
    plane: PermissionPlane,
    asks: mpsc::UnboundedReceiver<AskRequest>,
    block: Option<Arc<Notify>>,
) -> (
    crate::server::AppState,
    Arc<SessionEngine>,
    AgentSpec,
    SessionId,
) {
    let (app, engine, agent, session) = approval_builder(rounds, plane, asks, block).await;
    (app.build(), engine, agent, session)
}

async fn approval_builder(
    rounds: Vec<Vec<FakeStep>>,
    plane: PermissionPlane,
    asks: mpsc::UnboundedReceiver<AskRequest>,
    block: Option<Arc<Notify>>,
) -> (
    crate::server::AppStateBuilder,
    Arc<SessionEngine>,
    AgentSpec,
    SessionId,
) {
    let engine = approval_engine(
        SessionStore::connect_memory().await.unwrap(),
        rounds,
        plane,
        block,
    );
    let agent = AgentSpec {
        name: AgentName::new("build"),
        model: ModelRef::new("fake"),
        system_prompt: String::new(),
        workdir: std::env::temp_dir(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            project: None,
            kind: SessionKind::Project,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: agent.workdir.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
    let app = crate::server::AppState::builder(engine.clone(), Arc::new(agent.clone()))
        .with_permission_requests(asks);
    (app, engine, agent, session)
}

fn approval_engine(
    store: SessionStore,
    rounds: Vec<Vec<FakeStep>>,
    plane: PermissionPlane,
    block: Option<Arc<Notify>>,
) -> Arc<SessionEngine> {
    let provider = FakeProvider::scripted_turns(rounds);
    let tools = Arc::new(ToolRegistry::default());
    // This probe exercises command authorization and returns its input.
    // The gated fixture uses an explicit barrier to order a policy change.
    let command_effects = if block.is_some() {
        ToolCallEffects::new(EffectClass::SessionControl, Exclusivity::Exclusive)
    } else {
        ToolCallEffects::read_only()
    };
    tools
        .register_resolved(
            crate::tool::ResolvedTool::new(Arc::new(Probe(block)), ToolPermission::Command)
                .with_effects(Arc::new(move |_, _| command_effects.clone())),
            &[],
            None,
        )
        .unwrap();
    for name in ["edit", "read", "skill"] {
        let permission = if name == "read" {
            ToolPermission::ReadOnly
        } else {
            ToolPermission::Tool
        };
        let resolved = crate::tool::ResolvedTool::new(
            Arc::new(crate::tool::NamedTool::new(name, Arc::new(Probe(None)))),
            permission,
        )
        .with_effects(Arc::new(move |input, workdir| {
            let write = name == "edit";
            let effects = if write {
                ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
            } else {
                ToolCallEffects::read_only()
            };
            if name == "skill" {
                effects
            } else {
                effects.with_path(workdir, input["path"].as_str(), !write, write)
            }
        }));
        tools.register_resolved(resolved, &[], None).unwrap();
    }
    Arc::new(SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::server::test_support::test_runtime(tools),
        plane,
        EventBus::default(),
    ))
}

async fn next_ask(events: &mut broadcast::Receiver<PendingEvent>) -> PermissionRequestView {
    match events.recv().await.unwrap() {
        PendingEvent::PermissionRequested(view) => view,
        _ => panic!("expected permission request"),
    }
}

async fn resolved(events: &mut broadcast::Receiver<PendingEvent>, expected: &str) {
    let PendingEvent::Resolved { id, .. } = events.recv().await.unwrap() else {
        panic!("expected interaction resolution");
    };
    assert_eq!(id, expected);
}

async fn respond(app: &crate::server::AppState, id: &str, allowed: bool, persist: bool) -> bool {
    let response = crate::server::router(app.clone())
        .oneshot(
            Request::post(format!("/v2/interactions/{id}/respond"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"permission": {"allowed": allowed, "persist": persist}}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    if response.status() == axum::http::StatusCode::NOT_FOUND {
        return false;
    }
    assert!(response.status().is_success());
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&body).unwrap()["applied"] == true
}

async fn outcomes(engine: &SessionEngine, session: SessionId) -> (usize, Vec<String>) {
    let mut successes = 0;
    let mut errors = Vec::new();
    for entry in engine.store().replay(session).await.unwrap() {
        match entry.event {
            Event::ToolResult { .. } => successes += 1,
            Event::ToolError { message_text, .. } => errors.push(message_text),
            _ => {}
        }
    }
    (successes, errors)
}

#[tokio::test]
async fn all_one_hundred_allowed_calls_finish_while_one_hundred_wait() {
    let commands = std::iter::once("park sample 0".into())
        .chain((0..100).map(|i| format!("ready {i}")))
        .chain((1..100).map(|i| format!("park sample {i}")))
        .collect();
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let st = app.server_state();
    let mut requests = st.permission_requests.subscribe();
    let mut events = engine.bus().subscribe();
    let client = async {
        let ask = next_ask(&mut requests).await;
        assert_eq!(ask.resource, "park sample 0");
        let first_call = loop {
            if let Event::ToolCallRequested { call, .. } = events.recv().await.unwrap().event {
                break call;
            }
        };
        assert_eq!(ask.call_id, Some(first_call));
        let mut executed = 0;
        while executed < 100 {
            if let Event::ToolResult { .. } = events.recv().await.unwrap().event {
                executed += 1;
            }
        }
        assert_eq!(outcomes(&engine, session).await, (100, Vec::new()));
        assert_eq!(st.permission_requests.count().await, 1);
        assert!(requests.try_recv().is_err());
        assert_eq!(ask.always, ["park sample *"]);
        assert!(respond(&app, &ask.id, true, true).await);
        resolved(&mut requests, &ask.id).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await, (200, Vec::new()));
    assert_eq!(st.permission_requests.count().await, 0);
    assert_eq!(
        st.permission_requests.list_saved(None).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn id_deduplicating_v2_client_replies_to_exactly_the_fifo_head() {
    for reject_first in [false, true] {
        let commands = (0..3).map(|i| format!("park sample {i}")).collect();
        let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
        let st = app.server_state();
        let mut events = st.permission_requests.subscribe();
        let client = async {
            let mut answered = HashSet::new();
            let mut calls = HashSet::new();
            for index in 0..3 {
                let ask = next_ask(&mut events).await;
                assert!(answered.insert(ask.id.clone()));
                assert!(calls.insert(ask.call_id.unwrap()));
                assert_eq!(ask.resource, format!("park sample {index}"));
                let group = ask.group.unwrap();
                assert_eq!(group.member_count, 3 - index as u32);
                assert_eq!(
                    group.sample_members[0].call_id,
                    ask.call_id.unwrap().to_string()
                );
                assert_eq!(st.permission_requests.count().await, 1);
                assert!(respond(&app, &ask.id, index != 0 || !reject_first, false).await);
                resolved(&mut events, &ask.id).await;
                assert!(!respond(&app, &ask.id, true, false).await);
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                client
            )
        })
        .await
        .unwrap();
        result.unwrap();
        let (success, errors) = outcomes(&engine, session).await;
        assert_eq!(success, if reject_first { 2 } else { 3 });
        assert_eq!(errors.len(), usize::from(reject_first));
        assert_eq!(st.permission_requests.count().await, 0);
        assert!(
            st.permission_requests
                .list_saved(None)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn cap_fails_fast_and_cancellation_resolves_every_open_group() {
    let commands = (0..33).map(|i| format!("park-{i}")).collect();
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let st = app.server_state();
    let mut requests = st.permission_requests.subscribe();
    let mut events = engine.bus().subscribe();
    let cancel = CancellationToken::new();
    let client = async {
        let mut ids = HashSet::new();
        for _ in 0..32 {
            ids.insert(next_ask(&mut requests).await.id);
        }
        loop {
            if let Event::ToolError { message_text, .. } = events.recv().await.unwrap().event {
                assert!(message_text.contains("Narrow or batch"));
                break;
            }
        }
        assert_eq!(st.permission_requests.count().await, 32);
        cancel.cancel();
        while !ids.is_empty() {
            let PendingEvent::Resolved { id, .. } = requests.recv().await.unwrap() else {
                panic!("only resolution events should follow cancellation");
            };
            assert!(ids.remove(&id));
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(engine.run_turn(session, &agent, cancel.clone()), client)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(st.permission_requests.count().await, 0);
}

#[tokio::test]
async fn dont_ask_and_bypass_do_not_publish_interactions() {
    for mode in [PermissionModel::DontAsk, PermissionModel::Bypass] {
        let (app, engine, agent, session) = fixture(vec!["park sample".into()], mode, None).await;
        let st = app.server_state();
        let mut requests = st.permission_requests.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.run_turn(session, &agent, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(st.permission_requests.count().await, 0);
        assert!(requests.try_recv().is_err());
        let (success, errors) = outcomes(&engine, session).await;
        assert_eq!(success, usize::from(mode == PermissionModel::Bypass));
        assert_eq!(errors.len(), usize::from(mode == PermissionModel::DontAsk));
    }
}

#[tokio::test]
async fn live_deny_or_revocation_fences_a_parked_call_before_dispatch() {
    for revoke in [false, true] {
        let barrier = Arc::new(Notify::new());
        let commands = vec!["ready barrier".into(), "park sample 1".into()];
        let (app, engine, agent, session) =
            fixture(commands, PermissionModel::Default, Some(barrier.clone())).await;
        let st = app.server_state();
        let mut requests = st.permission_requests.subscribe();
        let client = async {
            let ask = next_ask(&mut requests).await;
            if revoke {
                assert!(respond(&app, &ask.id, true, true).await);
                let saved = st.permission_requests.list_saved(None).await.unwrap();
                assert_eq!(saved.len(), 1);
                st.permission_requests
                    .remove_saved(&saved[0].id, engine.permission_plane())
                    .await
                    .unwrap();
            } else {
                engine.permission_plane().replace_policy(
                    PermissionPolicy::compile(PermissionRuleSpec {
                        deny: vec!["Bash(park *)".into()],
                        allow: vec!["Bash(ready *)".into()],
                        ..Default::default()
                    })
                    .unwrap(),
                );
                assert!(respond(&app, &ask.id, true, false).await);
            }
            barrier.notify_one();
            if revoke {
                resolved(&mut requests, &ask.id).await;
                let fresh = next_ask(&mut requests).await;
                assert_ne!(fresh.id, ask.id);
                assert_eq!(fresh.call_id, ask.call_id);
                assert!(respond(&app, &fresh.id, false, false).await);
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                client
            )
        })
        .await
        .unwrap();
        result.unwrap();
        let (success, errors) = outcomes(&engine, session).await;
        assert_eq!(success, 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("permission denied"));
    }
}

fn call(name: &str, input: Value) -> FakeStep {
    FakeStep::ToolCall {
        name: name.into(),
        input,
    }
}

#[tokio::test]
async fn exhausting_a_grant_reparks_its_second_call_without_stalling_ready_work() {
    use crate::tool::permission_batch::{ApprovalScope, ScopedGrant};
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane.with_policy(
        PermissionPolicy::compile(PermissionRuleSpec {
            allow: vec!["Bash(ready *)".into()],
            deny: vec!["Bash(blocked *)".into()],
            ..Default::default()
        })
        .unwrap(),
    );
    let shell = |command| call("probe", json!({"command":command}));
    let rounds = vec![
        vec![shell("park sample arm")],
        vec![
            shell("park sample 1"),
            shell("park sample 2"),
            shell("ready after"),
            shell("blocked after"),
        ],
        vec![FakeStep::Text("done".into())],
    ];
    let (app, engine, agent, session) = approval_fixture(rounds, plane, asks, None).await;
    let st = app.server_state();
    let mut prompts = st.permission_requests.subscribe();
    let mut events = engine.bus().subscribe();
    let client = async {
        let first = next_ask(&mut prompts).await;
        let key = st.permission_requests.inner.lock().await[&first.id]
            .group
            .key
            .clone()
            .unwrap();
        engine
            .issue_scoped_grant(
                session,
                ScopedGrant::new(key, ApprovalScope::Session, Some(1), 0),
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(respond(&app, &first.id, false, false).await);
        resolved(&mut prompts, &first.id).await;
        let second = next_ask(&mut prompts).await;
        assert!(matches!(
            second.resource.as_str(),
            "park sample 1" | "park sample 2"
        ));
        let mut successes = 0;
        while successes < 2 {
            if matches!(events.recv().await.unwrap().event, Event::ToolResult { .. }) {
                successes += 1;
            }
        }
        assert_eq!(outcomes(&engine, session).await.0, 2);
        assert!(respond(&app, &second.id, true, false).await);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    let (successes, errors) = outcomes(&engine, session).await;
    assert_eq!((successes, errors.len()), (3, 2));

    use hya_native_v3_wire::domain::permission::{
        PermissionGrantRef, PermissionOutcome, PermissionRevocation, PermissionSource,
    };
    let log = engine.store().replay(session).await.unwrap();
    let issued = log
        .iter()
        .find_map(|entry| match &entry.event {
            Event::PermissionGrantIssued { grant, .. } => Some(grant),
            _ => None,
        })
        .unwrap();
    assert_eq!(issued.source, PermissionSource::User);
    assert_eq!(issued.budget, Some(1));
    assert!(log.iter().any(|entry| matches!(&entry.event,
        Event::PermissionGrantRevoked { grant, reason: PermissionRevocation::Exhausted, .. }
        if grant.id == issued.id && grant.budget == Some(0)
    )));
    let requests: Vec<_> = log
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::ToolCallRequested { call, input, .. } => {
                Some((*call, input["command"].as_str().unwrap()))
            }
            _ => None,
        })
        .collect();
    let authority = |command: &str| {
        let (ordinal, (call, _)) = requests
            .iter()
            .enumerate()
            .find(|(_, (_, requested))| *requested == command)
            .unwrap();
        log.iter()
            .filter_map(|entry| match &entry.event {
                Event::PermissionBatchDecided { batch, .. } if batch.step == 1 => {
                    let start = requests
                        .iter()
                        .position(|(request, _)| *request == batch.first_call)
                        .unwrap();
                    let offset = ordinal.checked_sub(start)?;
                    let run = batch.attribution.iter().find(|run| run.covers(offset))?;
                    Some((
                        *call,
                        run.generation.unwrap_or(batch.snapshot_generation),
                        run,
                        batch,
                    ))
                }
                _ => None,
            })
            .next_back()
            .unwrap()
    };
    let (_, generation, granted, _) = authority("park sample 1");
    assert_eq!(generation, issued.snapshot_generation);
    assert_eq!(
        granted.grants,
        [PermissionGrantRef {
            session,
            id: issued.id.clone()
        }]
    );
    assert_eq!(granted.outcome, PermissionOutcome::Allowed);
    let (_, _, allowed, _) = authority("ready after");
    assert_eq!(allowed.rule_ids, ["allow:Bash(ready *)"]);
    let (call, _, denied, batch) = authority("blocked after");
    assert_eq!(denied.rule_ids, ["deny:Bash(blocked *)"]);
    assert_eq!(denied.outcome, PermissionOutcome::Denied);
    assert!(batch.denied_calls.contains(&call));
    let projection = hya_native_v3_wire::domain::Projection::from_events(&log);
    assert!(projection.session.active_grants.is_empty());
    assert!(projection.session.pending_groups.is_empty());
}

#[tokio::test]
async fn ready_work_runs_ahead_of_legacy_invocation_asks_and_disjoint_writes() {
    for legacy in [false, true] {
        // Without a compiled policy the gate takes `legacy_call_approval`:
        // under the Default model `edit` asks and `read` is allowed.
        let (plane, asks) = if legacy {
            PermissionPlane::new_with_policy(
                PermissionRules::default(),
                crate::tool::InvocationPolicy::default(),
            )
        } else {
            let (plane, asks) = PermissionPlane::new(PermissionRules::default());
            let plane = plane.with_policy(
                PermissionPolicy::compile(PermissionRuleSpec {
                    allow: vec!["Read(independent)".into()],
                    ..Default::default()
                })
                .unwrap(),
            );
            (plane, asks)
        };
        let calls = vec![
            call("edit", json!({"path":"shared"})),
            call("read", json!({"path":"independent"})),
        ];
        let (app, engine, agent, session) = approval_fixture(vec![calls], plane, asks, None).await;
        let st = app.server_state();
        let mut requests = st.permission_requests.subscribe();
        let mut events = engine.bus().subscribe();
        let client = async {
            let ask = next_ask(&mut requests).await;
            // The legacy ask names the tool's exact subject, not the path.
            assert_eq!(ask.resource, if legacy { "edit" } else { "shared" });
            loop {
                if let Event::ToolResult { call, .. } = events.recv().await.unwrap().event {
                    assert_ne!(Some(call), ask.call_id);
                    break;
                }
            }
            assert!(respond(&app, &ask.id, true, false).await);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                client
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(outcomes(&engine, session).await.0, 2);
    }
}

#[tokio::test]
async fn persistent_reject_settles_the_group_without_rotating() {
    let (app, engine, agent, session) = fixture(
        (0..3).map(|i| format!("park sample {i}")).collect(),
        PermissionModel::Default,
        None,
    )
    .await;
    let mut events = app.server_state().permission_requests.subscribe();
    let client = async {
        let head = next_ask(&mut events).await;
        assert!(respond(&app, &head.id, false, true).await);
        resolved(&mut events, &head.id).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    let (success, errors) = outcomes(&engine, session).await;
    assert_eq!((success, errors.len()), (0, 3));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn rejecting_a_check_resolves_its_sibling_before_other_calls_finish() {
    let barrier = Arc::new(Notify::new());
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane.with_policy(
        PermissionPolicy::compile(PermissionRuleSpec {
            allow: vec!["Bash(ready *)".into()],
            ..Default::default()
        })
        .unwrap(),
    );
    let calls = vec![
        call("edit", json!({"path":"/hya-outside/sibling"})),
        call("probe", json!({"command":"ready barrier"})),
    ];
    let (app, engine, agent, session) =
        approval_fixture(vec![calls], plane, asks, Some(barrier.clone())).await;
    let st = app.server_state();
    let mut events = st.permission_requests.subscribe();
    let client = async {
        let head = next_ask(&mut events).await;
        let sibling = next_ask(&mut events).await;
        assert_eq!(head.call_id, sibling.call_id);
        assert!(respond(&app, &head.id, false, false).await);
        let mut resolved = HashSet::new();
        for _ in 0..2 {
            let PendingEvent::Resolved { id, .. } = events.recv().await.unwrap() else {
                panic!("expected resolution")
            };
            resolved.insert(id);
        }
        assert_eq!(resolved, HashSet::from([head.id, sibling.id]));
        assert_eq!(st.permission_requests.count().await, 0);
        barrier.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await.1.len(), 1);
}

#[tokio::test]
async fn sdk_answers_rotated_empty_always_prompts() {
    use hya_api::v2 as pb;
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane =
        plane.with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
    let calls = (0..3)
        .map(|i| call("edit", json!({"path":format!("file-{i}")})))
        .collect();
    let (app, engine, agent, session) = approval_fixture(vec![calls], plane, asks, None).await;
    let mut events = app.server_state().permission_requests.subscribe();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sdk = hya_api::sdk::Sdk::new(format!("http://{}", listener.local_addr().unwrap()), "");
    let stop = CancellationToken::new();
    let server = crate::server::build(app);
    let task = {
        let shutdown = stop.clone().cancelled_owned();
        tokio::spawn(async move { server.serve(listener, shutdown).await })
    };
    let client = async {
        let mut ids = HashSet::new();
        for _ in 0..3 {
            let prompt = next_ask(&mut events).await;
            let listed = sdk.list_interactions().await.unwrap();
            assert_eq!(listed.len(), 1);
            let view = &listed[0];
            assert_eq!(view.id, prompt.id);
            assert!(ids.insert(view.id.clone()));
            assert_eq!(
                serde_json::to_value(&view.payload).unwrap()["always"],
                json!([])
            );
            assert!(
                sdk.respond_interaction(
                    &view.id,
                    pb::respond_interaction_request::Response::Permission(pb::PermissionResponse {
                        allowed: true,
                        persist: false
                    })
                )
                .await
                .unwrap()
            );
            resolved(&mut events, &view.id).await;
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await.0, 3);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn remembered_skill_overrides_ask_on_the_next_matching_call() {
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane.with_policy(
        PermissionPolicy::compile(PermissionRuleSpec {
            ask: vec!["Skill(guide)".into()],
            ..Default::default()
        })
        .unwrap(),
    );
    let skill = || vec![call("skill", json!({"name":"guide"}))];
    let (app, engine, agent, session) =
        approval_fixture(vec![skill(), skill()], plane, asks, None).await;
    let mut events = app.server_state().permission_requests.subscribe();
    let client = async {
        let ask = next_ask(&mut events).await;
        assert_eq!(ask.action, "skill");
        assert!(respond(&app, &ask.id, true, true).await);
        resolved(&mut events, &ask.id).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await, (2, vec![]));
    assert!(events.try_recv().is_err());
}

struct SkillPermissionControl {
    plane: PermissionPlane,
    allow: std::sync::Mutex<Vec<String>>,
}

impl SkillPermissionControl {
    fn publish(&self, allow: &[String]) {
        self.plane.replace_policy(
            PermissionPolicy::compile(PermissionRuleSpec {
                ask: vec!["Skill(guide)".into()],
                allow: std::iter::once("Bash(ready *)".into())
                    .chain(allow.iter().cloned())
                    .collect(),
                ..Default::default()
            })
            .unwrap(),
        );
    }
}

impl crate::server::PermissionsControl for SkillPermissionControl {
    fn get_project_trust(
        &self,
        _: &std::path::Path,
    ) -> Result<crate::server::ProjectTrustView, String> {
        unreachable!("permission test does not use project trust")
    }

    fn set_project_trust<'a>(
        &'a self,
        _: &'a std::path::Path,
        _: crate::tool::ProjectTrust,
    ) -> BoxFuture<'a, Result<std::path::PathBuf, String>> {
        unreachable!("permission test does not use project trust")
    }

    fn list_rules(&self) -> Result<Vec<crate::server::StoredRuleView>, String> {
        Ok(self
            .allow
            .lock()
            .unwrap()
            .iter()
            .map(|rule| crate::server::StoredRuleView {
                id: "skill-rule".into(),
                project_path: None,
                permission: crate::server::RulePermission::Allow,
                rule: rule.clone(),
            })
            .collect())
    }

    fn add_grant<'a>(
        &'a self,
        root: Option<&'a std::path::Path>,
        action: crate::tool::Action,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            assert!(root.is_none());
            let mut allow = self.allow.lock().unwrap();
            allow.push(crate::tool::format_rule_for_grant(action, pattern));
            self.publish(&allow);
            Ok(())
        })
    }

    fn add_remembered_grant<'a>(
        &'a self,
        _project_root: Option<&'a std::path::Path>,
        _action: crate::tool::Action,
        _rule: &'a str,
        _pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        unreachable!("the skill control only receives ordinary rules")
    }

    fn delete_rule<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let mut allow = self.allow.lock().unwrap();
            if id != "skill-rule" || allow.is_empty() {
                return Ok(false);
            }
            allow.clear();
            self.publish(&allow);
            Ok(true)
        })
    }
}

#[tokio::test]
async fn ordinary_skill_approval_is_listed_and_revoked_through_permission_control() {
    let barrier = Arc::new(Notify::new());
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane =
        plane.with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
    let control = Arc::new(SkillPermissionControl {
        plane: plane.clone(),
        allow: std::sync::Mutex::default(),
    });
    control.publish(&[]);
    let skill = || call("skill", json!({"name":"guide"}));
    let calls = vec![
        vec![skill()],
        vec![skill(), call("probe", json!({"command":"ready barrier"}))],
        vec![skill()],
    ];
    let (app, engine, agent, session) =
        approval_builder(calls, plane, asks, Some(barrier.clone())).await;
    let app = app.with_permissions_control(control).build();
    let router = crate::server::router(app.clone());
    let st = app.server_state();
    let mut requests = st.permission_requests.subscribe();
    let mut events = engine.bus().subscribe();
    let client = async {
        let first = next_ask(&mut requests).await;
        assert!(respond(&app, &first.id, true, true).await);
        resolved(&mut requests, &first.id).await;
        let mut succeeded = 0;
        while succeeded < 2 {
            if matches!(events.recv().await.unwrap().event, Event::ToolResult { .. }) {
                succeeded += 1;
            }
        }

        assert!(
            st.permission_requests
                .list_saved(None)
                .await
                .unwrap()
                .is_empty()
        );
        let listed = router
            .clone()
            .oneshot(
                Request::get("/v2/permissions/rules")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(listed.status().is_success());
        let listed = axum::body::to_bytes(listed.into_body(), 4096)
            .await
            .unwrap();
        let listed: Value = serde_json::from_slice(&listed).unwrap();
        assert_eq!(listed["rules"][0]["rule"], "Skill(guide)");
        let id = listed["rules"][0]["id"].as_str().unwrap();
        let deleted = router
            .oneshot(
                Request::delete(format!("/v2/permissions/rules/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(deleted.status().is_success());

        barrier.notify_one();
        let fresh = next_ask(&mut requests).await;
        assert_ne!(fresh.id, first.id);
        assert_eq!(fresh.action, "skill");
        assert!(respond(&app, &fresh.id, false, false).await);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    let (success, errors) = outcomes(&engine, session).await;
    assert_eq!((success, errors.len()), (3, 1));
}

#[tokio::test]
async fn unsavable_exact_bash_prompt_omits_always_and_rejects_persistent_reply() {
    let (app, engine, agent, session) =
        fixture(vec!["printf '*'".into()], PermissionModel::Default, None).await;
    let st = app.server_state();
    let mut requests = st.permission_requests.subscribe();
    let client = async {
        let ask = next_ask(&mut requests).await;
        assert!(ask.always.is_empty());
        assert!(st.permission_requests.list().await[0].always.is_empty());
        let Err(error) = st
            .permission_requests
            .reply(session, &ask.id, PermissionReply::Always, None, None)
            .await
        else {
            panic!("unsavable prompt must reject a persistent response")
        };
        assert!(error.text().contains("cannot be saved"));
        assert!(respond(&app, &ask.id, true, false).await);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await.0, 1);
    assert!(
        st.permission_requests
            .list_saved(None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn durable_permission_batch_is_compact_for_2560_calls() {
    use hya_native_v3_wire::domain::permission::PermissionOutcome;

    let (app, engine, agent, session) = fixture(
        (0..2560).map(|i| format!("park sample {i}")).collect(),
        PermissionModel::Default,
        None,
    )
    .await;
    let mut prompts = app.server_state().permission_requests.subscribe();
    let inspect = async {
        let ask = next_ask(&mut prompts).await;
        let log = engine.store().replay(session).await.unwrap();
        let requests: Vec<_> = log
            .iter()
            .filter_map(|entry| match entry.event {
                Event::ToolCallRequested { call, .. } => Some(call),
                _ => None,
            })
            .collect();
        let audits: Vec<_> = log
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match &entry.event {
                Event::PermissionBatchDecided { batch, .. } => Some((index, &entry.event, batch)),
                _ => None,
            })
            .collect();
        let [(index, event, batch)] = audits.as_slice() else {
            panic!("expected one permission batch at publication");
        };
        assert!(matches!(
            log[index - 1].event,
            Event::StepFinished { step: 0, .. }
        ));
        assert_eq!(requests.len(), 2560);
        assert_eq!(batch.first_call, requests[0]);
        assert_eq!(
            (batch.allowed_count, batch.denied_count, batch.pending_count),
            (0, 0, 2560)
        );
        assert_eq!(batch.groups.len(), 1);
        let group = ask.group.unwrap();
        assert_eq!(batch.groups[0].key, group.group_key);
        assert_eq!(batch.groups[0].pattern, group.group_pattern);
        assert_eq!(batch.attribution.len(), 1);
        assert_eq!(batch.attribution[0].outcome, PermissionOutcome::Pending);
        assert_eq!(batch.attribution[0].count, 2560);
        let bytes = serde_json::to_vec(event).unwrap().len();
        println!("PermissionBatchDecided: {bytes} bytes for 2560 calls in one group");
        assert!(bytes <= 2048);
        assert!(respond(&app, &ask.id, false, true).await);
    };
    let (finish, ()) = tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            inspect
        )
    })
    .await
    .unwrap();
    finish.unwrap();
    let log = engine.store().replay(session).await.unwrap();
    let events: Vec<_> = log
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::PermissionBatchDecided { batch, .. } => Some((&entry.event, batch)),
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 2);
    let (event, settlement) = events[1];
    assert!(settlement.settled);
    assert_eq!(settlement.denied_count, 2560);
    assert_eq!(settlement.attribution.len(), 1);
    assert_eq!(settlement.attribution[0].outcome, PermissionOutcome::Denied);
    assert_eq!(settlement.attribution[0].count, 2560);
    let bytes = serde_json::to_vec(event).unwrap().len();
    println!("PermissionBatchDecided settlement: {bytes} bytes for 2560 denied calls");
    assert!(bytes <= 2048);
    assert!(
        hya_native_v3_wire::domain::Projection::from_events(&log)
            .session
            .pending_groups
            .is_empty()
    );
}

struct AuditDbDir(std::path::PathBuf);

impl AuditDbDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(SessionId::new().to_string());
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for AuditDbDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn audit_policy() -> (PermissionPlane, mpsc::UnboundedReceiver<AskRequest>) {
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let policy = PermissionPolicy::compile(PermissionRuleSpec {
        allow: vec!["Bash(ready *)".into()],
        ..Default::default()
    })
    .unwrap();
    (plane.with_policy(policy), asks)
}

async fn audit_session(
    engine: &SessionEngine,
    workdir: &std::path::Path,
) -> (AgentSpec, SessionId) {
    let agent = AgentSpec {
        name: AgentName::new("build"),
        model: ModelRef::new("fake"),
        system_prompt: String::new(),
        workdir: workdir.into(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            project: None,
            kind: SessionKind::Project,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: workdir.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap();
    (agent, session)
}

async fn scoped_reply(
    app: &crate::server::AppState,
    engine: &SessionEngine,
    id: &str,
    scope: hya_api::v2::ApprovalScope,
    budget: u32,
) {
    use hya_api::v2 as pb;
    assert!(
        app.server_state()
            .permission_requests
            .reply_group(
                engine,
                id,
                pb::PermissionGroupResponse {
                    decision: pb::PermissionGroupDecision::Allow as i32,
                    scope: scope as i32,
                    budget: Some(budget),
                },
                None,
            )
            .await
            .unwrap_or_else(|error| panic!("group approval failed: {}", error.text()))
    );
}

fn command_round(commands: &[&str]) -> Vec<FakeStep> {
    commands
        .iter()
        .map(|cmd| call("probe", json!({"command": cmd})))
        .collect()
}

#[tokio::test]
async fn session_grants_keep_budget_authority_and_identity_after_sqlite_restart() {
    use hya_api::v2::ApprovalScope;
    let dir = AuditDbDir::new();
    let path = dir.path().join("grants.db");
    let path = path.to_str().unwrap();
    let (agent, session, revoked_id, retained_id, retained_generation) = {
        let (plane, asks) = audit_policy();
        let engine = approval_engine(
            SessionStore::connect(path).await.unwrap(),
            vec![
                command_round(&["park sample first", "park revoke first"]),
                vec![FakeStep::Text("done".into())],
            ],
            plane,
            None,
        );
        let (agent, session) = audit_session(&engine, dir.path()).await;
        let app = crate::server::AppState::builder(engine.clone(), Arc::new(agent.clone()))
            .with_permission_requests(asks)
            .build();
        let mut prompts = app.server_state().permission_requests.subscribe();
        let replies = async {
            let first = next_ask(&mut prompts).await;
            let second = next_ask(&mut prompts).await;
            scoped_reply(&app, &engine, &first.id, ApprovalScope::Session, 2).await;
            scoped_reply(&app, &engine, &second.id, ApprovalScope::Session, 2).await;
        };
        let (run, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                replies
            )
        })
        .await
        .unwrap();
        run.unwrap();
        let grants = engine.list_session_grants(session).await.unwrap();
        assert_eq!(grants.len(), 2);
        assert!(
            grants
                .iter()
                .all(|(_, grant)| grant.remaining_budget == Some(1))
        );
        let (retained_id, retained) = grants
            .iter()
            .find(|(_, grant)| grant.pattern == "park sample *")
            .unwrap();
        let (revoked_id, _) = grants
            .iter()
            .find(|(_, grant)| grant.pattern == "park revoke *")
            .unwrap();
        (
            agent,
            session,
            *revoked_id,
            *retained_id,
            retained.issued_at_generation,
        )
    };

    let (plane, asks) = audit_policy();
    let engine = approval_engine(
        SessionStore::connect(path).await.unwrap(),
        vec![
            command_round(&["park sample second"]),
            vec![FakeStep::Text("done".into())],
            command_round(&["park sample third", "park revoke second"]),
            vec![FakeStep::Text("done".into())],
        ],
        plane,
        None,
    );
    let app = crate::server::AppState::builder(engine.clone(), Arc::new(agent.clone()))
        .with_permission_requests(asks)
        .build();
    let mut prompts = app.server_state().permission_requests.subscribe();
    let grants = engine.list_session_grants(session).await.unwrap();
    assert_eq!(grants.len(), 2);
    let (_, retained) = grants.iter().find(|(id, _)| *id == retained_id).unwrap();
    assert_eq!(retained.remaining_budget, Some(1));
    assert_eq!(retained.issued_at_generation, retained_generation);
    assert!(
        engine
            .revoke_session_grant(session, revoked_id)
            .await
            .unwrap()
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(prompts.try_recv().is_err());
    assert!(
        engine
            .list_session_grants(session)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(engine.store().replay(session).await.unwrap().iter().any(|entry| matches!(
        &entry.event, Event::PermissionGrantRevoked { grant, reason: hya_native_v3_wire::domain::permission::PermissionRevocation::Exhausted, .. }
        if grant.pattern == "park sample *" && grant.budget == Some(0)
    )));
    let replies = async {
        let first = next_ask(&mut prompts).await;
        let second = next_ask(&mut prompts).await;
        assert_eq!(first.resource, "park sample third");
        assert_eq!(second.resource, "park revoke second");
        assert!(respond(&app, &first.id, false, true).await);
        assert!(respond(&app, &second.id, false, true).await);
    };
    let (run, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            replies
        )
    })
    .await
    .unwrap();
    run.unwrap();
    assert_eq!(outcomes(&engine, session).await.0, 3);
}

#[tokio::test]
async fn sqlite_result_carries_final_grant_while_sibling_is_parked() {
    use hya_api::v2::ApprovalScope;
    use hya_native_v3_wire::domain::permission::PermissionOutcome;
    let dir = AuditDbDir::new();
    let path = dir.path().join("partial.db");
    let path = path.to_str().unwrap();
    let (plane, asks) = audit_policy();
    let engine = approval_engine(
        SessionStore::connect(path).await.unwrap(),
        vec![command_round(&["park sample first", "park sibling first"])],
        plane,
        None,
    );
    let (agent, session) = audit_session(&engine, dir.path()).await;
    let app = crate::server::AppState::builder(engine.clone(), Arc::new(agent.clone()))
        .with_permission_requests(asks)
        .build();
    let mut prompts = app.server_state().permission_requests.subscribe();
    let mut events = engine.bus().subscribe();
    let cancel = CancellationToken::new();
    let inspect = async {
        let first = next_ask(&mut prompts).await;
        let sibling = next_ask(&mut prompts).await;
        let call = first.call_id.unwrap();
        scoped_reply(&app, &engine, &first.id, ApprovalScope::Step, 1).await;
        loop {
            if matches!(events.recv().await.unwrap().event, Event::ToolResult { call: done, .. } if done == call)
            {
                break;
            }
        }
        let reader = SessionStore::connect_read_only(path).await.unwrap();
        let log = reader.replay(session).await.unwrap();
        let grant = log
            .iter()
            .find_map(|entry| match &entry.event {
                Event::PermissionGrantIssued { grant, .. } => Some(grant),
                _ => None,
            })
            .unwrap();
        let proof = log
            .iter()
            .find_map(|entry| match &entry.event {
                Event::ToolResult {
                    call: done,
                    authorization,
                    ..
                } if *done == call => authorization.as_ref(),
                _ => None,
            })
            .unwrap();
        assert_eq!(proof.outcome, PermissionOutcome::Allowed);
        assert_eq!(proof.grants.len(), 1);
        assert_eq!(proof.grants[0].id, grant.id);
        assert_eq!(proof.grants[0].session, session);
        assert!(
            app.server_state()
                .permission_requests
                .session_for(&sibling.id)
                .await
                .is_some()
        );
        assert!(!log.iter().any(|entry| matches!(&entry.event, Event::PermissionBatchDecided { batch, .. } if batch.settled)));
        cancel.cancel();
    };
    let (run, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(engine.run_turn(session, &agent, cancel.clone()), inspect)
    })
    .await
    .unwrap();
    run.unwrap();
}

#[tokio::test]
async fn interleaved_rule_and_group_decisions_use_two_attribution_entries() {
    let commands = (0..2560)
        .map(|i| {
            if i % 2 == 0 {
                format!("ready command {i}")
            } else {
                format!("park sample {i}")
            }
        })
        .collect();
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let mut prompts = app.server_state().permission_requests.subscribe();
    let cancel = CancellationToken::new();
    let inspect = async {
        let _ = next_ask(&mut prompts).await;
        let log = engine.store().replay(session).await.unwrap();
        let (event, batch) = log
            .iter()
            .find_map(|entry| match &entry.event {
                Event::PermissionBatchDecided { batch, .. } => Some((&entry.event, batch)),
                _ => None,
            })
            .unwrap();
        assert_eq!(batch.allowed_count, 1280);
        assert_eq!(batch.pending_count, 1280);
        assert_eq!(batch.attribution.len(), 2);
        for i in 0..2560 {
            assert!(batch.attribution[i % 2].covers(i));
            assert!(!batch.attribution[1 - i % 2].covers(i));
        }
        let bytes = serde_json::to_vec(event).unwrap().len();
        println!("interleaved rule/group: {bytes} bytes");
        assert!(bytes <= 2048);
        cancel.cancel();
    };
    let (run, ()) = tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(engine.run_turn(session, &agent, cancel.clone()), inspect)
    })
    .await
    .unwrap();
    run.unwrap();
}

#[tokio::test]
async fn interleaved_inline_todos_share_one_step_audit() {
    let calls = (0..256)
        .flat_map(|i| {
            [
                call("probe", json!({"command": format!("ready command {i}")})),
                call("todo", json!({"ops": []})),
            ]
        })
        .collect();
    let (plane, asks) = audit_policy();
    let (_, engine, agent, session) = approval_fixture(
        vec![calls, vec![FakeStep::Text("done".into())]],
        plane,
        asks,
        None,
    )
    .await;
    tokio::time::timeout(
        Duration::from_secs(45),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let log = engine.store().replay(session).await.unwrap();
    let audits: Vec<_> = log
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::PermissionBatchDecided { batch, .. } => Some((&entry.event, batch)),
            _ => None,
        })
        .collect();
    let [(event, batch)] = audits.as_slice() else {
        panic!("expected one audit, got {}", audits.len())
    };
    assert_eq!(batch.allowed_count, 256);
    assert_eq!(batch.attribution.len(), 1);
    assert_eq!(batch.attribution[0].stride, Some(2));
    assert_eq!(
        log.iter()
            .filter(|entry| matches!(entry.event, Event::ToolCallRequested { .. }))
            .count(),
        512
    );
    let bytes = serde_json::to_vec(event).unwrap().len();
    println!("interleaved inline/delegated: {bytes} bytes");
    assert!(bytes <= 2048);
}

#[tokio::test]
async fn irregular_interleaving_packs_2560_call_audit_under_two_kib() {
    let commands = (0..2560)
        .map(|i| {
            if i % 3 == 2 {
                format!("ready command {i}")
            } else {
                format!("park sample {i}")
            }
        })
        .collect();
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let mut prompts = app.server_state().permission_requests.subscribe();
    let cancel = CancellationToken::new();
    let inspect = async {
        let _ = next_ask(&mut prompts).await;
        let log = engine.store().replay(session).await.unwrap();
        let batch = log
            .iter()
            .find_map(|entry| match &entry.event {
                Event::PermissionBatchDecided { batch, .. } => Some(batch),
                _ => None,
            })
            .unwrap();
        assert_eq!((batch.pending_count, batch.allowed_count), (1707, 853));
        assert_eq!(batch.attribution.len(), 2);
        assert!(batch.attribution[0].bitset_b64.is_some());
        assert!(batch.attribution[0].additional_runs.is_empty());
        for i in 0..2560 {
            let allowed = usize::from(i % 3 == 2);
            assert!(batch.attribution[allowed].covers(i));
            assert!(!batch.attribution[1 - allowed].covers(i));
        }
        assert!(batch.attribution.iter().all(|entry| !entry.covers(2560)));
        cancel.cancel();
    };
    let (run, ()) = tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(engine.run_turn(session, &agent, cancel.clone()), inspect)
    })
    .await
    .unwrap();
    run.unwrap();
    let log = engine.store().replay(session).await.unwrap();
    let sizes: Vec<_> = log
        .iter()
        .filter(|entry| matches!(entry.event, Event::PermissionBatchDecided { .. }))
        .map(|entry| serde_json::to_vec(&entry.event).unwrap().len())
        .collect();
    let total: usize = sizes.iter().sum();
    println!("irregular 2,560-call audit: {sizes:?}, {total} bytes total");
    assert_eq!(sizes.len(), 2);
    assert!(total < 2048, "{sizes:?}");
}

#[tokio::test]
async fn finite_grant_budgets_checkpoint_once_per_wave_and_reopen_exactly() {
    use hya_api::v2::ApprovalScope;
    use hya_native_v3_wire::domain::permission::PermissionRevocation;

    for (budget, uses) in [(2560u32, 2560u32), (100, 50)] {
        let dir = AuditDbDir::new();
        let db = dir.path().join("budget.db");
        let path = db.to_str().unwrap();
        let session = {
            let (plane, asks) = audit_policy();
            let calls = (0..uses)
                .map(|i| call("probe", json!({ "command": format!("park sample {i}") })))
                .collect();
            let engine = approval_engine(
                SessionStore::connect(path).await.unwrap(),
                vec![calls, vec![FakeStep::Text("done".into())]],
                plane,
                None,
            );
            let (agent, session) = audit_session(&engine, dir.path()).await;
            let app = crate::server::AppState::builder(engine.clone(), Arc::new(agent.clone()))
                .with_permission_requests(asks)
                .build();
            let mut prompts = app.server_state().permission_requests.subscribe();
            let approve = async {
                let group = next_ask(&mut prompts).await;
                assert_eq!(group.group.as_ref().unwrap().member_count, uses);
                scoped_reply(&app, &engine, &group.id, ApprovalScope::Session, budget).await;
            };
            let (run, ()) = tokio::time::timeout(Duration::from_secs(60), async {
                tokio::join!(
                    engine.run_turn(session, &agent, CancellationToken::new()),
                    approve
                )
            })
            .await
            .unwrap();
            run.unwrap();
            assert_eq!(
                outcomes(&engine, session).await,
                (uses as usize, Vec::new())
            );
            let log = engine.store().replay(session).await.unwrap();
            let balances: Vec<_> = log
                .iter()
                .filter_map(|entry| match &entry.event {
                    Event::PermissionGrantBudgetChanged { budget, .. } => {
                        Some((entry.seq, *budget))
                    }
                    Event::PermissionGrantRevoked {
                        reason: PermissionRevocation::Exhausted,
                        grant,
                        ..
                    } => Some((entry.seq, grant.budget.unwrap())),
                    _ => None,
                })
                .collect();
            println!(
                "{uses}-call finite-budget wave: {} budget events, {} uses left",
                balances.len(),
                budget - uses
            );
            assert_eq!(balances.len(), 1);
            assert_eq!(balances[0].1, budget - uses);
            if budget > uses {
                let last_result = log
                    .iter()
                    .rev()
                    .find(|entry| matches!(entry.event, Event::ToolResult { .. }))
                    .unwrap();
                assert_eq!(last_result.seq.0 + 1, balances[0].0.0);
            }
            session
        };
        let (plane, _) = audit_policy();
        let reopened = approval_engine(
            SessionStore::connect(path).await.unwrap(),
            Vec::new(),
            plane,
            None,
        );
        let grants = reopened.list_session_grants(session).await.unwrap();
        if budget > uses {
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].1.remaining_budget, Some(budget - uses));
        } else {
            assert!(grants.is_empty());
        }
    }
}
