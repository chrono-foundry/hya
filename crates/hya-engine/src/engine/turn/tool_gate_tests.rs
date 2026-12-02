#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_proto::{AgentName, Event, ModelRef, SessionKind, ToolName, ToolSchema};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_runtime_abi::{
    HookPoint, HostError, HostRuntime, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
};
use hya_tool::{PermissionPlane, PermissionRules, Tool, ToolCtx, ToolError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::append_steer_notice;
use crate::engine::{AgentSpec, SessionEngine};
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

/// Records the `notices` flag each after-hook call sees.
struct NoticesProbe {
    seen: Arc<Mutex<Vec<bool>>>,
}

#[async_trait]
impl NativeHook for NoticesProbe {
    fn id(&self) -> &str {
        "notices-probe"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        self.seen.lock().unwrap().push(input.notices);
        Ok(NativeToolAfterOutcome::Continue {
            result: input.result,
        })
    }
}

async fn engine(provider: impl Into<Arc<FakeProvider>>, rules: PermissionRules) -> SessionEngine {
    let tools = hya_tool::ToolRegistry::default();
    tools.register(Arc::new(ProbeTool)).unwrap();
    SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(provider.into())),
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
    let tools = hya_tool::ToolRegistry::default();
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
    engine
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
        )
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("follow AGENTS.md".to_owned())]
    );
}

#[tokio::test]
async fn shell_tool_after_hooks_see_no_notices() {
    let rules = PermissionRules::new(vec![hya_tool::Rule::new(
        hya_tool::Action::Bash,
        "**",
        hya_tool::Mode::Allow,
    )]);
    let engine = engine(FakeProvider::scripted(vec![]), rules).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = engine.clone().with_hooks(Arc::new(NoticesProbe {
        seen: Arc::clone(&seen),
    }));
    let (session, agent) = root_session(&engine, "hya-main").await;
    engine
        .run_claimed_shell(
            session,
            hya_proto::MessageId::new(),
            &agent,
            None,
            crate::ClaimedUserTool {
                tool: ToolName::new("bash"),
                input: json!({ "command": "true" }),
            },
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    assert_eq!(*seen.lock().unwrap(), vec![false]);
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
    let tools = hya_tool::ToolRegistry::default();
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
    let engine = engine.clone().with_hooks(Arc::new(NoticesProbe {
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
    // Round 1: a partial page, then the rest of its round; round 2: a
    // withholding final page, then an ordinary call; round 3: a turn-ending
    // call, then the rest of its round.
    assert_eq!(
        *seen.lock().unwrap(),
        vec![false, false, false, true, false, false]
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
        .with_hooks(Arc::new(NoticesProbe {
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
    assert_eq!(*seen.lock().unwrap(), vec![false, false]);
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

#[derive(Default)]
struct RefreshProbe {
    generation: std::sync::atomic::AtomicU64,
    binds: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl crate::RuntimeCatalogRefresh for RefreshProbe {
    fn input_generation(&self) -> Option<u64> {
        Some(self.generation.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn watch_scope(
        &self,
        _: &crate::RuntimeRegistry,
        _: &crate::CatalogScope,
        _: &std::path::Path,
    ) {
        self.binds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    async fn refresh_if_changed(
        &self,
        _: &crate::RuntimeRegistry,
    ) -> Result<bool, crate::CoreError> {
        Ok(false)
    }
}

#[tokio::test]
async fn unchanged_project_rounds_skip_scope_discovery_and_binding() {
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        calls(&[("probe", json!({}))]),
        calls(&[("probe", json!({}))]),
        calls(&[("probe", json!({}))]),
        vec![FakeStep::Text("done".into())],
    ]));
    let refresh = Arc::new(RefreshProbe::default());
    let engine = engine(provider.clone(), PermissionRules::default())
        .await
        .with_catalog_refresh(refresh.clone());
    let workdir = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let project = engine
        .store()
        .create_project("test", std::slice::from_ref(&workdir))
        .await
        .unwrap();
    let agent = AgentSpec {
        name: "build".into(),
        model: "fake".into(),
        workdir: workdir.clone().into(),
        system_prompt: String::new(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir,
            project: Some(project.id),
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    let before = refresh.binds.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap(),
        hya_proto::FinishReason::Stop,
    );
    assert_eq!(provider.requests().len(), 4);
    assert_eq!(
        refresh.binds.load(std::sync::atomic::Ordering::Relaxed) - before,
        1,
        "only activation should enter the bind path that queries Project roots and discovers sources",
    );
}
