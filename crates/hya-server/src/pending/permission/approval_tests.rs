#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, http::Request};
use hya_engine::{AgentSpec, CreateSession, EventBus, SessionEngine};
use hya_proto::{AgentName, Event, ModelRef, SessionKind, ToolName, ToolSchema};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_tool::{
    PermissionModel, PermissionPolicy, PermissionRuleSpec, PermissionRules, Tool, ToolCtx,
    ToolError, ToolPermission, ToolRegistry,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::*;

mod wire_tests;

struct Probe(Option<Arc<Notify>>);

#[async_trait::async_trait]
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

    async fn execute(&self, _: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        if input["command"] == "ready barrier" {
            self.0.as_ref().unwrap().notified().await;
        }
        Ok(input)
    }
}

async fn fixture(
    commands: Vec<String>,
    mode: PermissionModel,
    block: Option<Arc<Notify>>,
) -> (crate::AppState, Arc<SessionEngine>, AgentSpec, SessionId) {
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
) -> (crate::AppState, Arc<SessionEngine>, AgentSpec, SessionId) {
    let provider = FakeProvider::scripted_turns(rounds);
    let tools = Arc::new(ToolRegistry::default());
    tools
        .register_with_permission(Arc::new(Probe(block)), ToolPermission::Command)
        .unwrap();
    for name in ["edit", "read", "skill"] {
        tools
            .register_with_permission(
                Arc::new(hya_tool::NamedTool::new(name, Arc::new(Probe(None)))),
                if name == "read" {
                    ToolPermission::ReadOnly
                } else {
                    ToolPermission::Tool
                },
            )
            .unwrap();
    }
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::test_support::test_runtime(tools),
        plane,
        EventBus::default(),
    ));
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
    let app = crate::AppState::new(engine.clone(), Arc::new(agent.clone()))
        .with_permission_requests(asks);
    (app, engine, agent, session)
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

async fn respond(app: &crate::AppState, id: &str, allowed: bool, persist: bool) -> bool {
    let response = crate::router(app.clone())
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
        let commands = vec!["park sample 1".into(), "ready barrier".into()];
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
    use hya_tool::permission_batch::{ApprovalScope, ScopedGrant};
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane.with_policy(
        PermissionPolicy::compile(PermissionRuleSpec {
            allow: vec!["Bash(ready *)".into()],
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
            .unwrap();
        assert!(respond(&app, &first.id, false, false).await);
        resolved(&mut prompts, &first.id).await;
        let second = next_ask(&mut prompts).await;
        assert_eq!(second.resource, "park sample 2");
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
    assert_eq!(outcomes(&engine, session).await.0, 3);
}

#[tokio::test]
async fn ready_work_runs_ahead_of_legacy_invocation_asks_and_same_path_writes() {
    for legacy in [false, true] {
        let (plane, asks) = if legacy {
            PermissionPlane::new_with_policy(
                PermissionRules::default(),
                hya_tool::InvocationPolicy::compile(
                    PermissionModel::Default,
                    vec![hya_tool::InvocationRule {
                        target: hya_tool::PermissionTarget::Command,
                        selector: "^ready ".into(),
                        permission: hya_tool::Mode::Allow,
                    }],
                )
                .unwrap(),
            )
        } else {
            let (plane, asks) = PermissionPlane::new(PermissionRules::default());
            let plane = plane.with_policy(
                PermissionPolicy::compile(PermissionRuleSpec {
                    allow: vec!["Read(shared)".into()],
                    ..Default::default()
                })
                .unwrap(),
            );
            (plane, asks)
        };
        let calls = if legacy {
            vec![
                call("probe", json!({"command":"park sample"})),
                call("probe", json!({"command":"ready sample"})),
            ]
        } else {
            vec![
                call("edit", json!({"path":"shared"})),
                call("read", json!({"path":"shared"})),
            ]
        };
        let (app, engine, agent, session) = approval_fixture(vec![calls], plane, asks, None).await;
        let st = app.server_state();
        let mut requests = st.permission_requests.subscribe();
        let mut events = engine.bus().subscribe();
        let client = async {
            let ask = next_ask(&mut requests).await;
            assert_eq!(ask.resource, if legacy { "park sample" } else { "shared" });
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
    let sdk = hya_sdk::Sdk::new(format!("http://{}", listener.local_addr().unwrap()), "");
    let stop = CancellationToken::new();
    let server = crate::build(app);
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

#[async_trait::async_trait]
impl crate::PermissionsControl for SkillPermissionControl {
    fn get_project_trust(&self, _: &std::path::Path) -> Result<crate::ProjectTrustView, String> {
        unreachable!("permission test does not use project trust")
    }

    async fn set_project_trust(
        &self,
        _: &std::path::Path,
        _: hya_tool::ProjectTrust,
    ) -> Result<std::path::PathBuf, String> {
        unreachable!("permission test does not use project trust")
    }

    fn list_rules(&self) -> Result<Vec<crate::StoredRuleView>, String> {
        Ok(self
            .allow
            .lock()
            .unwrap()
            .iter()
            .map(|rule| crate::StoredRuleView {
                id: "skill-rule".into(),
                project_path: None,
                permission: crate::RulePermission::Allow,
                rule: rule.clone(),
            })
            .collect())
    }

    async fn add_grant(
        &self,
        root: Option<&std::path::Path>,
        action: hya_tool::Action,
        pattern: &str,
    ) -> Result<(), String> {
        assert!(root.is_none());
        let mut allow = self.allow.lock().unwrap();
        allow.push(hya_tool::format_rule_for_grant(action, pattern));
        self.publish(&allow);
        Ok(())
    }

    async fn delete_rule(&self, id: &str) -> Result<bool, String> {
        let mut allow = self.allow.lock().unwrap();
        if id != "skill-rule" || allow.is_empty() {
            return Ok(false);
        }
        allow.clear();
        self.publish(&allow);
        Ok(true)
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
        approval_fixture(calls, plane, asks, Some(barrier.clone())).await;
    let app = app.with_permissions_control(control);
    let router = crate::router(app.clone());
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
