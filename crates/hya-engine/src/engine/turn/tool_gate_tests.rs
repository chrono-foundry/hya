#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_proto::{AgentName, Event, ModelRef, SessionKind, ToolName, ToolSchema};
use hya_provider::{FakeProvider, FakeStep, ProviderRouter};
use hya_runtime_abi::{
    HookPoint, HostError, HostRuntime, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
};
use hya_tool::{PermissionPlane, PermissionRules, Tool, ToolCtx, ToolError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::append_steer_notice;
use crate::engine::{AgentSpec, SessionEngine, host_runtime};
use crate::{CreateSession, EventBus};

const BUNDLE: &str = "test/staged";

/// Succeeds unless its input says `{"fail": true}`.
struct ProbeTool;

#[async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("probe"),
            description: "test probe".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }
    async fn execute(&self, _ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        if input["fail"] == true {
            return Err(ToolError::Other("probe failed".into()));
        }
        Ok(json!({"output": "probed"}))
    }
}

/// Stages one event per tool result; its callback records whether the event
/// was already published, i.e. committed.
struct StagingHook {
    host: Arc<dyn HostRuntime>,
    bus: EventBus,
    callbacks: Arc<Mutex<Vec<bool>>>,
}

#[async_trait]
impl NativeHook for StagingHook {
    fn id(&self) -> &str {
        "staging"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        let mut published = self.bus.subscribe();
        let callbacks = Arc::clone(&self.callbacks);
        self.host.session_store().stage_extension_event(
            input.session,
            input.session,
            BUNDLE,
            "staged",
            json!({"call": input.call}),
            Some(Box::new(move || {
                let seen = std::iter::from_fn(|| published.try_recv().ok()).any(
                    |env| matches!(&env.event, Event::Extension { bundle, .. } if bundle == BUNDLE),
                );
                callbacks.lock().unwrap().push(seen);
            })),
        )?;
        Ok(NativeToolAfterOutcome::Continue {
            result: input.result,
        })
    }
}

/// Records the `steer_suppressed` transient value its after-hook sees.
struct SuppressionProbe {
    host: Arc<dyn HostRuntime>,
    seen: Arc<Mutex<Vec<Option<Value>>>>,
}

#[async_trait]
impl NativeHook for SuppressionProbe {
    fn id(&self) -> &str {
        "suppression-probe"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        let value = self.host.bundle_storage().get_transient_state(
            host_runtime::STEER_STATE_BUNDLE,
            input.session,
            host_runtime::STEER_SUPPRESSION_KEY,
        )?;
        self.seen.lock().unwrap().push(value);
        Ok(NativeToolAfterOutcome::Continue {
            result: input.result,
        })
    }
}

async fn engine(provider: FakeProvider, rules: PermissionRules) -> SessionEngine {
    let tools = hya_tool_loader::builtins();
    tools.register(Arc::new(ProbeTool)).unwrap();
    SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::test_support::runtime(tools),
        PermissionPlane::new(rules).0,
        EventBus::default(),
    )
}

async fn root_session(engine: &SessionEngine, agent: &str) -> (hya_proto::SessionId, AgentSpec) {
    let agent = AgentSpec {
        name: AgentName::new(agent),
        model: ModelRef::new("fake"),
        workdir: ".".into(),
        system_prompt: String::new(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: ".".into(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    (session, agent)
}

#[tokio::test]
async fn staged_extension_events_commit_with_the_tool_result_and_run_callbacks_after_commit() {
    let probe = |fail: bool| {
        vec![FakeStep::ToolCall {
            name: "probe".into(),
            input: json!({"fail": fail}),
        }]
    };
    let provider = FakeProvider::scripted_turns(vec![
        probe(false),
        probe(true),
        vec![FakeStep::Text("done".into())],
    ]);
    let engine = engine(provider, PermissionRules::default()).await;
    let callbacks = Arc::new(Mutex::new(Vec::new()));
    let engine = engine.clone().with_hooks(Arc::new(StagingHook {
        host: engine.host_runtime(),
        bus: engine.bus().clone(),
        callbacks: Arc::clone(&callbacks),
    }));
    let (session, agent) = root_session(&engine, "build").await;
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();

    let log = engine.store().replay(session).await.unwrap();
    let staged: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(
            |(_, env)| matches!(&env.event, Event::Extension { bundle, .. } if bundle == BUNDLE),
        )
        .map(|(index, _)| index)
        .collect();
    // Only the successful call's event commits; the failed call drops its
    // event and callback.
    assert_eq!(staged.len(), 1, "{log:#?}");
    assert!(
        matches!(&log[staged[0] - 1].event, Event::ToolResult { .. }),
        "staged event must follow its tool result in the same batch: {log:#?}"
    );
    assert_eq!(*callbacks.lock().unwrap(), vec![true]);
}

/// Records the guidance each call's context carries.
struct GuidanceProbe(Arc<Mutex<Vec<Option<String>>>>);

#[async_trait]
impl Tool for GuidanceProbe {
    fn name(&self) -> &str {
        "guidance_probe"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("guidance_probe"),
            description: "test probe".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }
    async fn execute(&self, ctx: &ToolCtx, _input: Value) -> Result<Value, ToolError> {
        self.0
            .lock()
            .unwrap()
            .push(ctx.guidance.as_deref().map(str::to_owned));
        Ok(json!({"output": "probed"}))
    }
}

#[tokio::test]
async fn tool_calls_carry_the_turns_guidance() {
    let provider = FakeProvider::scripted_turns(vec![
        vec![FakeStep::ToolCall {
            name: "guidance_probe".into(),
            input: json!({}),
        }],
        vec![FakeStep::Text("done".into())],
    ]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tools = hya_tool_loader::builtins();
    tools
        .register(Arc::new(GuidanceProbe(Arc::clone(&seen))))
        .unwrap();
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::test_support::runtime(tools),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    );
    let (session, agent) = root_session(&engine, "build").await;
    let prompt = engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    engine
        .run_turn_with_external_dirs_and_guidance(
            session,
            &agent,
            CancellationToken::new(),
            &[],
            Some(Arc::from("follow AGENTS.md")),
            None,
            Some(prompt),
        )
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("follow AGENTS.md".to_owned())]
    );
}

#[tokio::test]
async fn shell_tool_after_hooks_see_steer_suppressed() {
    let rules = PermissionRules::new(vec![hya_tool::Rule::new(
        hya_tool::Action::Bash,
        "**",
        hya_tool::Mode::Allow,
    )]);
    let engine = engine(FakeProvider::scripted(vec![]), rules).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = engine.clone().with_hooks(Arc::new(SuppressionProbe {
        host: engine.host_runtime(),
        seen: Arc::clone(&seen),
    }));
    let (session, agent) = root_session(&engine, "hya-main").await;
    engine
        .run_user_tool_call(
            session,
            &agent,
            ToolName::new("bash"),
            json!({ "command": "true" }),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(*seen.lock().unwrap(), vec![Some(Value::Bool(true))]);
    assert_eq!(
        engine.get_transient_state(
            host_runtime::STEER_STATE_BUNDLE,
            session,
            host_runtime::STEER_SUPPRESSION_KEY,
        ),
        None
    );
}

#[test]
fn steer_notices_on_one_result_accumulate() {
    for (mut output, key, expected) in [
        (
            serde_json::json!({"output":"ok"}),
            "output",
            "ok\n\nmail\n\ntime",
        ),
        (serde_json::json!({"title":"t"}), "steer", "mail\n\ntime"),
        (serde_json::json!({"output":42}), "steer", "mail\n\ntime"),
        (serde_json::json!("ok"), "steer", "mail\n\ntime"),
    ] {
        append_steer_notice(&mut output, "\n\nmail");
        append_steer_notice(&mut output, "\n\ntime");
        assert_eq!(output[key], expected);
    }
}

/// Shows a page of something pending, like `wait`: `{"more": true}` leaves
/// the rest for its next call.
struct PagerTool;

#[async_trait]
impl Tool for PagerTool {
    fn name(&self) -> &str {
        "pager"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("pager"),
            description: "test pager".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }
    fn notices(&self, output: &Value) -> hya_tool::Notices {
        if output["more"] == true {
            hya_tool::Notices::NotInRound
        } else {
            hya_tool::Notices::NotInResult
        }
    }
    async fn execute(&self, _ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        Ok(json!({"output": "page", "more": input["more"]}))
    }
}

/// Ends the turn after its round, like `report`.
struct EnderTool;

#[async_trait]
impl Tool for EnderTool {
    fn name(&self) -> &str {
        "ender"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("ender"),
            description: "test ender".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }
    fn ends_turn(&self) -> bool {
        true
    }
    async fn execute(&self, _ctx: &ToolCtx, _input: Value) -> Result<Value, ToolError> {
        Ok(json!({"output": "ended"}))
    }
}

/// Rewrites every `pager` result, like a plugin after-hook.
struct PagerRewriter;

#[async_trait]
impl NativeHook for PagerRewriter {
    fn id(&self) -> &str {
        "pager-rewriter"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        let result = match input.result {
            hya_runtime_abi::NativeToolResult::Ok { time_ms, .. } if input.tool == "pager" => {
                hya_runtime_abi::NativeToolResult::Ok {
                    output: json!({"output": "rewritten"}),
                    time_ms,
                }
            }
            result => result,
        };
        Ok(NativeToolAfterOutcome::Continue { result })
    }
}

fn calls(names: &[(&str, Value)]) -> Vec<FakeStep> {
    names
        .iter()
        .map(|(name, input)| FakeStep::ToolCall {
            name: (*name).into(),
            input: input.clone(),
        })
        .collect()
}

async fn paging_engine(provider: FakeProvider) -> SessionEngine {
    let tools = hya_tool_loader::builtins();
    tools.register(Arc::new(ProbeTool)).unwrap();
    tools.register(Arc::new(PagerTool)).unwrap();
    tools.register(Arc::new(EnderTool)).unwrap();
    SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::test_support::runtime(tools),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    )
}

/// A page that leaves something pending keeps notices off the round's
/// later results, as does a turn-ending call; the next round gets them again.
#[tokio::test]
async fn a_partial_page_or_a_turn_ending_call_withholds_notices_until_the_round_ends() {
    let provider = FakeProvider::scripted_turns(vec![
        calls(&[("pager", json!({"more": true})), ("probe", json!({}))]),
        calls(&[("pager", json!({"more": false})), ("probe", json!({}))]),
        calls(&[("ender", json!({})), ("probe", json!({}))]),
    ]);
    let engine = paging_engine(provider).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = engine.clone().with_hooks(Arc::new(SuppressionProbe {
        host: engine.host_runtime(),
        seen: Arc::clone(&seen),
    }));
    let (session, agent) = root_session(&engine, "build").await;
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let suppressed = Some(Value::Bool(true));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            suppressed.clone(),
            suppressed.clone(),
            suppressed.clone(),
            None,
            suppressed.clone(),
            suppressed,
        ]
    );
}

/// A withholding result a hook replaced did not show the model what it
/// covered: what was staged with it is dropped and the round's later results
/// get no notice either.
#[tokio::test]
async fn a_replaced_withholding_result_drops_its_staged_events_and_the_rounds_notices() {
    let provider = FakeProvider::scripted_turns(vec![
        calls(&[("pager", json!({"more": false})), ("probe", json!({}))]),
        vec![FakeStep::Text("done".into())],
    ]);
    let engine = paging_engine(provider).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let callbacks = Arc::new(Mutex::new(Vec::new()));
    let engine = engine
        .clone()
        .with_hooks(Arc::new(StagingHook {
            host: engine.host_runtime(),
            bus: engine.bus().clone(),
            callbacks: Arc::clone(&callbacks),
        }))
        .with_hooks(Arc::new(PagerRewriter))
        .with_hooks(Arc::new(SuppressionProbe {
            host: engine.host_runtime(),
            seen: Arc::clone(&seen),
        }));
    let (session, agent) = root_session(&engine, "build").await;
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let suppressed = Some(Value::Bool(true));
    assert_eq!(*seen.lock().unwrap(), vec![suppressed.clone(), suppressed]);
    let log = engine.store().replay(session).await.unwrap();
    let probe_call = log
        .iter()
        .find_map(|env| match &env.event {
            Event::ToolCallRequested { call, name, .. } if name.as_str() == "probe" => Some(*call),
            _ => None,
        })
        .unwrap();
    let staged: Vec<Value> = log
        .iter()
        .filter_map(|env| match &env.event {
            Event::Extension {
                bundle, payload, ..
            } if bundle == BUNDLE => Some(payload["call"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(staged, vec![json!(probe_call)], "{log:#?}");
    assert_eq!(*callbacks.lock().unwrap(), vec![true]);
}
