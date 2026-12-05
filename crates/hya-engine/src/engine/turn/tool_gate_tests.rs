#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use hya_native_v3_wire::domain::{AgentName, Event, ModelRef, SessionKind, ToolName, ToolSchema};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_tool::host_runtime::{
    HookPoint, HostError, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
};
use hya_tool::{PermissionPlane, PermissionRules, Tool, ToolCtx, ToolError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::append_steer_notice;
use crate::engine::{AgentSpec, SessionEngine};
use crate::{CreateSession, EventBus};
use futures::future::BoxFuture;

pub(super) const BUNDLE: &str = "test/staged";

/// Succeeds unless its input says `{"fail": true}`.
struct ProbeTool;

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
    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            if input["fail"] == true {
                return Err(ToolError::Other("probe failed".into()));
            }
            Ok(json!({"output": "probed"}))
        })
    }
}

/// Stages one event per tool result; its callback records whether the event
/// was already published, i.e. committed.
pub(super) struct StagingHook {
    pub(super) engine: SessionEngine,
    pub(super) bus: EventBus,
    pub(super) callbacks: Arc<Mutex<Vec<bool>>>,
}

impl NativeHook for StagingHook {
    fn id(&self) -> &str {
        "staging"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    fn tool_execute_after<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            let mut published = self.bus.subscribe();
            let callbacks = Arc::clone(&self.callbacks);
            self.engine.stage_extension_event(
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
        })
    }
}

/// Records the `notices` flag each after-hook call sees.
struct NoticesProbe {
    seen: Arc<Mutex<Vec<bool>>>,
}

impl NativeHook for NoticesProbe {
    fn id(&self) -> &str {
        "notices-probe"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    fn tool_execute_after<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(input.notices);
            Ok(NativeToolAfterOutcome::Continue {
                result: input.result,
            })
        })
    }
}

pub(super) async fn engine(
    provider: impl Into<Arc<FakeProvider>>,
    rules: PermissionRules,
) -> SessionEngine {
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

pub(super) async fn root_session(
    engine: &SessionEngine,
    agent: &str,
) -> (hya_native_v3_wire::domain::SessionId, AgentSpec) {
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
        engine: engine.clone(),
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
    assert!(engine.staged_events.lock().unwrap().is_empty());
}

/// Records the guidance each call's context carries.
struct GuidanceProbe(Arc<Mutex<Vec<Option<String>>>>);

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
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .push(ctx.guidance.as_deref().map(str::to_owned));
            Ok(json!({"output": "probed"}))
        })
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
            hya_native_v3_wire::domain::MessageId::new(),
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
    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { Ok(json!({"output": "page", "more": input["more"]})) })
    }
}

/// Ends the turn after its round, like `report`.
struct EnderTool;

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
    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { Ok(json!({"output": "ended"})) })
    }
}

/// Rewrites every `pager` result, like a plugin after-hook.
struct PagerRewriter;

impl NativeHook for PagerRewriter {
    fn id(&self) -> &str {
        "pager-rewriter"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }
    fn tool_execute_after<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            let result = match input.result {
                hya_tool::host_runtime::NativeToolResult::Ok { time_ms, .. }
                    if input.tool == "pager" =>
                {
                    hya_tool::host_runtime::NativeToolResult::Ok {
                        output: json!({"output": "rewritten"}),
                        time_ms,
                    }
                }
                result => result,
            };
            Ok(NativeToolAfterOutcome::Continue { result })
        })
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
    // call, which stops the later call before its after-hook.
    assert_eq!(
        *seen.lock().unwrap(),
        vec![false, false, false, true, false]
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
            engine: engine.clone(),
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
    assert!(engine.staged_events.lock().unwrap().is_empty());
}

#[derive(Default)]
struct RefreshProbe {
    generation: std::sync::atomic::AtomicU64,
    binds: std::sync::atomic::AtomicUsize,
}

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

    fn refresh_if_changed<'a>(
        &'a self,
        _: &'a crate::RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, hya_core::CoreError>> {
        Box::pin(async move { Ok(false) })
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
        hya_native_v3_wire::domain::FinishReason::Stop,
    );
    assert_eq!(provider.requests().len(), 4);
    assert_eq!(
        refresh.binds.load(std::sync::atomic::Ordering::Relaxed) - before,
        1,
        "only activation should enter the bind path that queries Project roots and discovers sources",
    );
}

#[tokio::test]
async fn step_hooks_finish_before_decision_and_prompt_uses_rewritten_path() {
    use hya_tool::host_runtime::{NativeToolBeforeInput, NativeToolBeforeOutcome};
    use hya_tool::{Action, Decision, PermissionPolicy, PermissionRuleSpec, Resource};

    struct RewritePath {
        outside: String,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    impl NativeHook for RewritePath {
        fn id(&self) -> &str {
            "rewrite-path"
        }

        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ToolExecuteBefore]
        }

        fn tool_execute_before<'a>(
            &'a self,
            input: NativeToolBeforeInput,
        ) -> BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(input.input.clone());
                Ok(if input.input["veto"] == true {
                    NativeToolBeforeOutcome::Veto {
                        reason: "test veto".into(),
                    }
                } else {
                    NativeToolBeforeOutcome::Continue {
                        input: json!({"path": self.outside}),
                    }
                })
            })
        }
    }

    let outside = std::env::temp_dir().join(format!(
        "hya-hook-step-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    std::fs::create_dir(&outside).unwrap();
    let path = outside.join("rewritten.txt").to_string_lossy().into_owned();
    let before = json!({"path":"original.txt"});
    let vetoed = json!({"path":"other.txt", "veto":true});
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "edit".into(),
                input: before.clone(),
            },
            FakeStep::ToolCall {
                name: "edit".into(),
                input: vetoed.clone(),
            },
        ],
        vec![FakeStep::Text("done".into())],
    ]);
    let tools = hya_tool::ToolRegistry::default();
    let effect_inputs = Arc::new(Mutex::new(Vec::new()));
    let recorded = effect_inputs.clone();
    tools
        .register_resolved(
            hya_tool::ResolvedTool::new(
                Arc::new(hya_tool::NamedTool::new("edit", Arc::new(ProbeTool))),
                hya_tool::ToolPermission::Tool,
            )
            .with_effects(Arc::new(move |input, workdir| {
                recorded.lock().unwrap().push(input.clone());
                use hya_tool::effects::{EffectClass, Exclusivity, ToolCallEffects};
                ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                    .with_path(workdir, input["path"].as_str(), true, true)
            })),
            &[],
            None,
        )
        .unwrap();
    let (plane, mut asks) = PermissionPlane::new(PermissionRules::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::test_support::runtime(tools),
        plane.with_policy(
            PermissionPolicy::compile(PermissionRuleSpec {
                allow: vec!["Edit(original.txt)".into()],
                ..PermissionRuleSpec::default()
            })
            .unwrap(),
        ),
        EventBus::default(),
    )
    .with_hooks(Arc::new(RewritePath {
        outside: path.clone(),
        seen: seen.clone(),
    }));
    let (session, agent) = root_session(&engine, "test-agent").await;
    let approvals = async {
        let edit = asks.recv().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), [before.clone(), vetoed.clone()]);
        {
            let classified = effect_inputs.lock().unwrap();
            // Before-hook waves classify proposed inputs. Only the rewritten,
            // non-vetoed call is classified again for execution and approval.
            assert_eq!(&classified[..2], [before, vetoed]);
            assert!(!classified[2..].is_empty());
            assert!(
                classified[2..]
                    .iter()
                    .all(|input| *input == json!({"path": path}))
            );
        }
        assert_eq!(edit.action, Action::Edit);
        assert_eq!(edit.resource, Resource::Path(path.clone()));
        let id = edit.call_id;
        edit.reply.send(Decision::AllowOnce).unwrap();
        let projection = engine
            .store()
            .read_projection_shared(session)
            .await
            .unwrap();
        assert!(
            projection
                .session
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| {
                    matches!(
                        part,
                        hya_native_v3_wire::domain::PartProjection::Tool {
                            call, state: hya_native_v3_wire::domain::ToolPartState::Running { input }, ..
                        } if Some(*call) == id && input["path"] == path
                    )
                })
        );
        let dir = asks.recv().await.unwrap();
        assert_eq!(dir.action, Action::ExternalDirectory);
        assert_eq!(
            dir.resource,
            Resource::Path(outside.join("*").to_string_lossy().into_owned())
        );
        assert_eq!(dir.call_id, id);
        dir.reply
            .send(Decision::Reject {
                feedback: Some("reject rewritten edit".into()),
            })
            .unwrap();
    };
    let run = engine.run_turn(session, &agent, CancellationToken::new());
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(run, approvals)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(asks.try_recv().is_err());
    let log = engine.store().replay(session).await.unwrap();
    let errors: Vec<_> = log
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::ToolError { message_text, .. } => Some(message_text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2);
    assert!(
        errors
            .iter()
            .any(|message| message.contains("reject rewritten edit"))
    );
    assert!(errors.contains(&"blocked by plugin: test veto"));
    std::fs::remove_dir_all(outside).unwrap();
}

struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "hya-step-recheck-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn permission_fixture(
    workdir: &std::path::Path,
    tools: hya_tool::ToolRegistry,
    calls: Vec<FakeStep>,
    spec: hya_tool::PermissionRuleSpec,
) -> (
    SessionEngine,
    hya_native_v3_wire::domain::SessionId,
    AgentSpec,
    tokio::sync::mpsc::UnboundedReceiver<hya_tool::AskRequest>,
) {
    permission_fixture_on(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        workdir,
        tools,
        calls,
        spec,
    )
    .await
}

async fn permission_fixture_on(
    store: hya_store::SessionStore,
    workdir: &std::path::Path,
    tools: hya_tool::ToolRegistry,
    calls: Vec<FakeStep>,
    spec: hya_tool::PermissionRuleSpec,
) -> (
    SessionEngine,
    hya_native_v3_wire::domain::SessionId,
    AgentSpec,
    tokio::sync::mpsc::UnboundedReceiver<hya_tool::AskRequest>,
) {
    let provider = FakeProvider::scripted_turns(vec![calls, vec![FakeStep::Text("done".into())]]);
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let engine = SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::test_support::runtime(tools),
        plane.with_policy(hya_tool::PermissionPolicy::compile(spec).unwrap()),
        EventBus::default(),
    );
    let agent = AgentSpec {
        name: AgentName::new("test-agent"),
        model: ModelRef::new("fake"),
        workdir: workdir.to_path_buf(),
        system_prompt: String::new(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: agent.workdir.to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    (engine, session, agent, asks)
}

fn model_call(tool: &str, input: Value) -> FakeStep {
    FakeStep::ToolCall {
        name: tool.into(),
        input,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_prior_tool_retargeting_a_symlink_redecides_prepared_denials_and_allows() {
    use hya_tool::PermissionRuleSpec;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Retarget {
        target: PathBuf,
    }

    impl Tool for Retarget {
        fn name(&self) -> &str {
            "retarget"
        }
        fn schema(&self) -> ToolSchema {
            ProbeTool.schema()
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let link = ctx.workdir.join("link");
                std::fs::remove_file(&link)?;
                symlink(&self.target, link)?;
                Ok(json!("retargeted"))
            })
        }
    }

    for initially_denied in [false, true] {
        let temp = TestDir::new();
        let root = temp.path().join("repo");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let inside_target = root.join("file");
        let outside_target = outside.join("file");
        let (before, after) = if initially_denied {
            (&outside_target, &inside_target)
        } else {
            (&inside_target, &outside_target)
        };
        symlink(before, root.join("link")).unwrap();
        let tools = hya_tool::ToolRegistry::default();
        tools
            .register(Arc::new(Retarget {
                target: after.clone(),
            }))
            .unwrap();
        tools
            .register(Arc::new(hya_tool::NamedTool::new(
                "read",
                Arc::new(ProbeTool),
            )))
            .unwrap();
        let (engine, session, agent, mut asks) = permission_fixture(
            &root,
            tools,
            vec![
                model_call("retarget", json!({})),
                model_call("read", json!({"path":"link"})),
            ],
            PermissionRuleSpec {
                allow: vec!["Tool(retarget)".into(), "Read(link)".into()],
                deny: vec![format!("Read({})", outside_target.display())],
                ..PermissionRuleSpec::default()
            },
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn(session, &agent, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        let log = engine.store().replay(session).await.unwrap();
        assert_eq!(
            log.iter()
                .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
                .count(),
            if initially_denied { 2 } else { 1 }
        );
        assert_eq!(
            log.iter()
                .filter(|entry| matches!(entry.event, Event::ToolError { .. }))
                .count(),
            if initially_denied { 0 } else { 1 }
        );
        assert!(asks.try_recv().is_err());
    }
}

#[tokio::test]
async fn later_checks_follow_live_policy_and_keep_same_capability_consent() {
    use hya_tool::{
        Action, Decision, PermissionPolicy, PermissionRuleSpec, RememberScope, Resource,
    };

    for deny_after_first in [false, true] {
        let temp = TestDir::new();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let outside = temp.path().join("target").to_string_lossy().into_owned();
        let tools = hya_tool::ToolRegistry::default();
        tools
            .register(Arc::new(hya_tool::NamedTool::new(
                "edit",
                Arc::new(ProbeTool),
            )))
            .unwrap();
        let (engine, session, agent, mut asks) = permission_fixture(
            &root,
            tools,
            vec![model_call("edit", json!({"path": outside}))],
            PermissionRuleSpec::default(),
        )
        .await;
        let replies = async {
            let first = asks.recv().await.unwrap();
            assert_eq!(
                (first.action, first.resource),
                (Action::Edit, Resource::Path(outside.clone()))
            );
            if deny_after_first {
                engine.permission_plane().replace_policy(
                    PermissionPolicy::compile(PermissionRuleSpec {
                        deny: vec![format!("ExternalDir({})", temp.path().display())],
                        ..PermissionRuleSpec::default()
                    })
                    .unwrap(),
                );
            }
            first.reply.send(Decision::AllowOnce).unwrap();
            let second = asks.recv().await.unwrap();
            assert_eq!(second.action, Action::ExternalDirectory);
            if deny_after_first {
                second.reply.send(Decision::AllowOnce).unwrap();
            } else {
                let RememberScope::Scoped {
                    pattern,
                    scope: Some(scope),
                } = second.remember
                else {
                    panic!("scoped external directory ask");
                };
                engine
                    .permission_plane()
                    .grant_scoped(scope, second.action, &pattern)
                    .await;
                second.reply.send(Decision::AllowAlways).unwrap();
            }
        };
        let (run, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                replies
            )
        })
        .await
        .unwrap();
        run.unwrap();
        assert!(asks.try_recv().is_err());
        let log = engine.store().replay(session).await.unwrap();
        if deny_after_first {
            assert!(log.iter().any(|entry| matches!(&entry.event, Event::ToolError { message_text, .. } if message_text.contains("ExternalDirectory"))));
        } else {
            assert!(
                log.iter()
                    .any(|entry| matches!(&entry.event, Event::ToolResult { .. }))
            );
        }
    }
}

#[tokio::test]
async fn bundled_mcp_saves_and_reports_the_public_selector() {
    use hya_tool::{Action, Decision, PermissionRuleSpec, Resource, ToolPermission};
    const PUBLIC: &str = "demo__mcp__server__find";
    const BRIDGE: &str = "mcp__demo_server__find";

    struct Bridge;
    impl Tool for Bridge {
        fn name(&self) -> &str {
            PUBLIC
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new(PUBLIC),
                ..ProbeTool.schema()
            }
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                ctx.permission
                    .assert(Action::Mcp, Resource::Command(BRIDGE.into()))
                    .await?;
                Ok(json!("found"))
            })
        }
    }

    for (deny, explicit_bridge_ask) in [(false, false), (true, false), (false, true)] {
        let tools = hya_tool::ToolRegistry::default();
        tools
            .register_with_permission(Arc::new(Bridge), ToolPermission::Mcp)
            .unwrap();
        let temp = TestDir::new();
        let (engine, session, agent, mut asks) = permission_fixture(
            temp.path(),
            tools,
            vec![model_call(PUBLIC, json!({})), model_call(PUBLIC, json!({}))],
            PermissionRuleSpec {
                deny: if deny {
                    vec![format!("Mcp({PUBLIC})")]
                } else {
                    vec![]
                },
                allow: if explicit_bridge_ask {
                    vec![format!("Mcp({PUBLIC})")]
                } else {
                    vec![]
                },
                ask: if explicit_bridge_ask {
                    vec![format!("Mcp({BRIDGE})")]
                } else {
                    vec![]
                },
                ..PermissionRuleSpec::default()
            },
        )
        .await;
        let reply = async {
            if explicit_bridge_ask {
                for _ in 0..2 {
                    let ask = asks.recv().await.unwrap();
                    assert_eq!(
                        (ask.action, ask.resource),
                        (Action::Mcp, Resource::Command(BRIDGE.into()))
                    );
                    ask.reply.send(Decision::AllowOnce).unwrap();
                }
            } else if !deny {
                let first = asks.recv().await.unwrap();
                let second = asks.recv().await.unwrap();
                engine
                    .permission_plane()
                    .grant_saved(Action::Mcp, PUBLIC)
                    .await;
                for ask in [first, second] {
                    assert_eq!(ask.resource, Resource::Command(PUBLIC.into()));
                    ask.reply.send(Decision::AllowAlways).unwrap();
                }
            }
        };
        let (run, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                reply
            )
        })
        .await
        .unwrap();
        run.unwrap();
        assert!(asks.try_recv().is_err());
        let log = engine.store().replay(session).await.unwrap();
        assert_eq!(log.iter().filter(|entry| {
            if deny {
                matches!(&entry.event, Event::ToolError { message_text, .. } if message_text.contains(PUBLIC) && !message_text.contains(BRIDGE))
            } else {
                matches!(entry.event, Event::ToolResult { .. })
            }
        }).count(), 2);
    }
}

#[tokio::test]
async fn edit_before_hook_sees_prior_inline_todo() {
    use hya_tool::host_runtime::{NativeToolBeforeInput, NativeToolBeforeOutcome};
    struct SeeTodos {
        engine: SessionEngine,
        seen: Arc<Mutex<Vec<String>>>,
    }
    impl NativeHook for SeeTodos {
        fn id(&self) -> &str {
            "see-todos"
        }
        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ToolExecuteBefore]
        }
        fn tool_execute_before<'a>(
            &'a self,
            input: NativeToolBeforeInput,
        ) -> BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
            Box::pin(async move {
                let projection = self
                    .engine
                    .store()
                    .read_projection_shared(input.session)
                    .await
                    .unwrap();
                self.seen.lock().unwrap().extend(
                    projection
                        .session
                        .todos
                        .iter()
                        .flatten()
                        .map(|todo| todo.content.clone()),
                );
                Ok(NativeToolBeforeOutcome::Continue { input: input.input })
            })
        }
    }

    let tools = hya_tool::ToolRegistry::default();
    tools
        .register(Arc::new(hya_tool::NamedTool::new(
            "edit",
            Arc::new(ProbeTool),
        )))
        .unwrap();
    let temp = TestDir::new();
    let (engine, session, agent, _asks) = permission_fixture(
        temp.path(),
        tools,
        vec![
            model_call(
                "todo",
                json!({"ops":[{"op":"add","content":"visible to the hook"}]}),
            ),
            model_call("edit", json!({"path":"file"})),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Edit(file)".into()],
            ..hya_tool::PermissionRuleSpec::default()
        },
    )
    .await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = engine.clone().with_hooks(Arc::new(SeeTodos {
        engine,
        seen: seen.clone(),
    }));
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), ["visible to the hook"]);
}

thread_local! {
    static BATCH_SIZES: std::cell::RefCell<Option<Vec<usize>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn record_batch_size(size: usize) {
    BATCH_SIZES.with_borrow_mut(|sizes| {
        if let Some(sizes) = sizes {
            sizes.push(size);
        }
    });
}

#[tokio::test]
async fn read_only_calls_reuse_step_decisions_until_a_mutating_tool_executes() {
    use hya_tool::PermissionRuleSpec;

    struct WriteMarker(std::path::PathBuf);

    impl Tool for WriteMarker {
        fn name(&self) -> &str {
            "mark"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new("mark"),
                ..ProbeTool.schema()
            }
        }
        fn execute<'a>(
            &'a self,
            _: &'a ToolCtx,
            _: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                std::fs::write(&self.0, "mutation")?;
                Ok(json!("marked"))
            })
        }
    }

    const READS: usize = 24;
    let temp = TestDir::new();
    let root = temp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let marker = temp.path().join("marker");
    for i in 0..2 * READS {
        std::fs::write(root.join(format!("read-{i}")), "file contents").unwrap();
    }
    let tools = hya_core::kernel::tools::standard_registry();
    tools
        .register(Arc::new(WriteMarker(marker.clone())))
        .unwrap();

    let reads = |first| {
        (first..first + READS).map(|i| model_call("read", json!({"path": format!("read-{i}")})))
    };
    let calls = reads(0)
        .chain(std::iter::once(model_call("mark", json!({}))))
        .chain(reads(READS))
        .collect();
    let (engine, session, agent, mut asks) = permission_fixture(
        &root,
        tools,
        calls,
        PermissionRuleSpec {
            allow: vec!["Tool(mark)".into(), "Read(*)".into()],
            ..PermissionRuleSpec::default()
        },
    )
    .await;

    BATCH_SIZES.with_borrow_mut(|sizes| *sizes = Some(Vec::new()));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await;
    let actual = BATCH_SIZES.with_borrow_mut(|sizes| sizes.take().unwrap());
    result.unwrap().unwrap();

    // First 24 reads and the writer use the original preparation. Each
    // subsequent read resolves once and uses that result at dispatch.
    let expected: Vec<_> = std::iter::once(2 * READS + 1)
        .chain(std::iter::repeat_n(1, READS))
        .collect();
    assert_eq!(actual, expected);
    assert!(asks.try_recv().is_err());
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "mutation");
    let log = engine.store().replay(session).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
            .count(),
        2 * READS + 1
    );
}

#[tokio::test]
async fn direct_allow_always_reply_releases_the_call_without_reparking() {
    use hya_tool::{Decision, PermissionRuleSpec};

    let tools = hya_tool::ToolRegistry::default();
    tools.register(Arc::new(ProbeTool)).unwrap();
    let dir = TestDir::new();
    let (engine, session, agent, mut asks) = permission_fixture(
        dir.path(),
        tools,
        vec![model_call("probe", json!({}))],
        PermissionRuleSpec::default(),
    )
    .await;
    let client = async {
        let ask = asks.recv().await.unwrap();
        ask.reply.send(Decision::AllowAlways).unwrap();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(asks.try_recv().is_err());
    let events = engine.store().replay(session).await.unwrap();
    assert!(
        events
            .iter()
            .any(|entry| matches!(entry.event, Event::ToolResult { .. }))
    );
}

#[derive(Default)]
struct Concurrency {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

struct ConcurrentTool {
    inner: Arc<dyn Tool>,
    counters: Arc<Concurrency>,
    rendezvous: Arc<tokio::sync::Barrier>,
}

impl Tool for ConcurrentTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn schema(&self) -> ToolSchema {
        self.inner.schema()
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let active = self.counters.active.fetch_add(1, Relaxed) + 1;
            self.counters.peak.fetch_max(active, Relaxed);
            self.rendezvous.wait().await;
            let result = self.inner.execute(ctx, input).await;
            self.counters.active.fetch_sub(1, Relaxed);
            result
        })
    }
}

fn counted_tool(name: &str, capacity: usize) -> (hya_tool::ToolRegistry, Arc<Concurrency>) {
    let resolved = hya_core::kernel::tools::standard_registry()
        .resolve(name)
        .unwrap();
    let counters = Arc::new(Concurrency::default());
    let inner = Arc::new(ConcurrentTool {
        inner: resolved.tool.clone(),
        counters: counters.clone(),
        rendezvous: Arc::new(tokio::sync::Barrier::new(capacity)),
    });
    let effects = resolved.clone();
    let tools = hya_tool::ToolRegistry::default();
    tools
        .register_resolved(
            hya_tool::ResolvedTool::new(inner, resolved.permission).with_effects(Arc::new(
                move |input, workdir| effects.call_effects(input, workdir),
            )),
            &[],
            None,
        )
        .unwrap();
    (tools, counters)
}

fn cap(engine: &SessionEngine, capacity: u32) {
    engine
        .configure_stream_governor(crate::engine::StreamGovernorPolicy {
            session_tools: capacity,
            ..Default::default()
        })
        .unwrap();
}

struct ToolHookPoints;

impl NativeHook for ToolHookPoints {
    fn id(&self) -> &str {
        "test-tool-hook-points"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteBefore, HookPoint::ToolExecuteAfter]
    }
}

#[tokio::test]
async fn parallel_wave_overlaps_before_and_after_interceptors() {
    use crate::hooks::{
        BeforeHookOutcome, HookChain, HookEntry, HookMatcher, HookMode, HostHook, HostToolHook,
        NativeToolBeforeInput, NativeToolResult,
    };
    use tokio::sync::Barrier;

    struct Rendezvous {
        before: Barrier,
        after: Barrier,
    }

    impl HostHook for Rendezvous {
        fn id(&self) -> &str {
            "rendezvous"
        }

        fn before<'a>(
            &'a self,
            _: Arc<NativeToolBeforeInput>,
        ) -> BoxFuture<'a, Result<BeforeHookOutcome, HostError>> {
            Box::pin(async move {
                self.before.wait().await;
                Ok(BeforeHookOutcome::Continue)
            })
        }

        fn after<'a>(
            &'a self,
            _: Arc<NativeToolAfterInput>,
        ) -> BoxFuture<'a, Result<Option<NativeToolResult>, HostError>> {
            Box::pin(async move {
                self.after.wait().await;
                Ok(None)
            })
        }
    }

    let temp = TestDir::new();
    for path in ["a", "b"] {
        std::fs::write(temp.path().join(path), path).unwrap();
    }
    let (tools, _) = counted_tool("read", 2);
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        ["a", "b"]
            .map(|path| model_call("read", json!({"path": path})))
            .into(),
        hya_tool::PermissionRuleSpec {
            allow: vec!["Read(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let callback = Arc::new(Rendezvous {
        before: Barrier::new(2),
        after: Barrier::new(2),
    });
    let registrations = ToolHookPoints
        .hook_points()
        .iter()
        .map(|&point| {
            HostToolHook::new(
                point,
                HookMatcher::parse("r* && effect == read_only", false).unwrap(),
                HookMode::Intercept,
                callback.clone(),
            )
        })
        .collect();
    let engine = engine.with_hook_chain(HookChain::new(vec![
        HookEntry::new(Arc::new(ToolHookPoints)).with_tool_hooks(registrations),
    ]));
    cap(&engine, 2);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(engine.stream_governor_metrics()[0].tools.admitted, 2);
}

#[derive(Default)]
struct AllowReadScope(std::sync::atomic::AtomicUsize);

impl crate::hooks::HostHook for AllowReadScope {
    fn id(&self) -> &str {
        "allow-read-scope"
    }

    fn before<'a>(
        &'a self,
        _: Arc<crate::hooks::NativeToolBeforeInput>,
    ) -> BoxFuture<'a, Result<crate::hooks::BeforeHookOutcome, HostError>> {
        Box::pin(async move {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::task::yield_now().await;
            Ok(crate::hooks::BeforeHookOutcome::Grant {
                directory: Some(".".into()),
            })
        })
    }
}

#[tokio::test]
async fn parallel_step_dispatches_2560_real_reads_at_its_cap_in_provider_part_order() {
    use std::sync::atomic::Ordering::Relaxed;

    const CALLS: usize = 2560;
    const CAPACITY: usize = 8;
    let temp = TestDir::new();
    let (tools, concurrency) = counted_tool("read", CAPACITY);
    let calls = (0..CALLS)
        .map(|index| {
            let path = format!("file-{index}");
            std::fs::write(temp.path().join(&path), index.to_string()).unwrap();
            model_call("read", json!({"path": path}))
        })
        .collect();
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        calls,
        hya_tool::PermissionRuleSpec {
            allow: vec!["Read(*)".into()],
            ..Default::default()
        },
    )
    .await;
    use crate::hooks::{HookChain, HookEntry, HookMatcher, HookMode, HostToolHook};
    let grant = Arc::new(AllowReadScope::default());
    let registered = HostToolHook::new(
        HookPoint::ToolExecuteBefore,
        HookMatcher::parse("read", false).unwrap(),
        HookMode::Intercept,
        grant.clone(),
    )
    .caching_grants();
    let engine = engine.with_hook_chain(HookChain::new(vec![
        HookEntry::new(Arc::new(ToolHookPoints)).with_tool_hooks(Arc::from([registered])),
    ]));
    cap(&engine, CAPACITY as u32);
    let started = std::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let elapsed = started.elapsed();
    let peak = concurrency.peak.load(Relaxed);
    let replay = engine.replay(session).await.unwrap();
    let requested: Vec<_> = replay
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::ToolCallRequested { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    let projection = engine
        .store()
        .read_projection_shared(session)
        .await
        .unwrap();
    let projected: Vec<_> = projection
        .session
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            hya_native_v3_wire::domain::PartProjection::Tool {
                call,
                state: hya_native_v3_wire::domain::ToolPartState::Completed { .. },
                ..
            } => Some(*call),
            _ => None,
        })
        .collect();
    assert_eq!(requested.len(), CALLS);
    assert_eq!(projected, requested);
    assert_eq!(peak, CAPACITY);
    assert_eq!(
        engine.stream_governor_metrics()[0].tools.admitted,
        CALLS as u64
    );
    let invocations = grant.0.load(Relaxed);
    assert_eq!(invocations, 1);
    eprintln!("{CALLS} matching calls, {invocations} interceptor invocation");
    eprintln!("{CALLS} filesystem reads in {elapsed:?}, peak in flight {peak}");
}

#[tokio::test]
async fn parallel_step_overlaps_disjoint_writes() {
    use std::sync::atomic::Ordering::Relaxed;

    let temp = TestDir::new();
    let (tools, concurrency) = counted_tool("write", 2);
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        vec![
            model_call("write", json!({"path": "a", "content": "first"})),
            model_call("write", json!({"path": "b", "content": "second"})),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Edit(*)".into(), "Write(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let started = std::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let elapsed = started.elapsed();
    let peak = concurrency.peak.load(Relaxed);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("a")).unwrap(),
        "first"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("b")).unwrap(),
        "second"
    );
    assert_eq!(peak, 2);
    eprintln!("2 disjoint filesystem writes in {elapsed:?}, peak in flight {peak}");
}

#[derive(Default)]
struct NormalizerProbe {
    active: std::sync::Mutex<std::collections::BTreeSet<std::path::PathBuf>>,
    peak: std::sync::atomic::AtomicUsize,
}

struct WaveNormalizer {
    probe: Arc<NormalizerProbe>,
    stage: &'static str,
    rendezvous: Option<Arc<tokio::sync::Barrier>>,
}

impl hya_tool::PostWriteNormalizer for WaveNormalizer {
    fn normalize<'a>(
        &'a self,
        _: &'a std::path::Path,
        path: &'a std::path::Path,
    ) -> BoxFuture<'a, hya_tool::PostWriteOutcome> {
        Box::pin(async move {
            {
                let mut active = self.probe.active.lock().unwrap();
                assert!(
                    active.insert(path.to_path_buf()),
                    "parallel normalizers on {path:?}"
                );
                self.probe
                    .peak
                    .fetch_max(active.len(), std::sync::atomic::Ordering::Relaxed);
            }
            let before = tokio::fs::read_to_string(path).await.unwrap();
            if let Some(rendezvous) = &self.rendezvous
                && before != "third"
            {
                rendezvous.wait().await;
            }
            if self.stage == "two" {
                assert!(before.ends_with("|one"), "normalizers ran out of order");
            }
            tokio::fs::write(path, format!("{before}|{}", self.stage))
                .await
                .unwrap();
            assert!(self.probe.active.lock().unwrap().remove(path));
            hya_tool::PostWriteOutcome {
                modified: true,
                warnings: Vec::new(),
            }
        })
    }
}

#[tokio::test]
async fn post_write_normalizers_overlap_disjoint_files_and_serialize_same_file() {
    let temp = TestDir::new();
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![
            model_call("write", json!({"path": "a", "content": "first"})),
            model_call("write", json!({"path": "b", "content": "second"})),
            model_call(
                "edit",
                json!({"path": "a", "old": "first|one|two", "new": "third"}),
            ),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Edit(*)".into(), "Write(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let probe = Arc::new(NormalizerProbe::default());
    engine
        .runtime_registry()
        .refresh(|candidate| {
            candidate.upsert_sources(vec![
                crate::RuntimeSource::new(
                    crate::RuntimeSourceId::bundle("test/normalizers"),
                    [0; 32],
                    Arc::new(()),
                    Vec::new(),
                )
                .with_native_integrations(
                    Vec::new(),
                    Vec::new(),
                    vec![
                        Arc::new(WaveNormalizer {
                            probe: probe.clone(),
                            stage: "one",
                            rendezvous: Some(Arc::new(tokio::sync::Barrier::new(2))),
                        }),
                        Arc::new(WaveNormalizer {
                            probe: probe.clone(),
                            stage: "two",
                            rendezvous: None,
                        }),
                    ],
                    Vec::new(),
                ),
            ])
        })
        .unwrap();
    cap(&engine, 3);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let peak = probe.peak.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(peak, 2);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("a")).unwrap(),
        "third|one|two"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("b")).unwrap(),
        "second|one|two"
    );
    let replay = engine.replay(session).await.unwrap();
    assert_eq!(
        replay
            .iter()
            .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
            .count(),
        3
    );
    eprintln!("post-write disjoint peak={peak}, same-path overlap=0, normalizer order=one,two");
}

#[tokio::test]
async fn parallel_writes_enforce_the_session_blob_cap_across_completion_batches() {
    use hya_core::kernel::file_snapshot::{MAX_FILE_BYTES, MAX_SESSION_BLOB_BYTES};
    use hya_native_v3_wire::domain::FileState;
    let temp = TestDir::new();
    let names = ["a", "b", "c", "d"];
    for (index, name) in names.iter().enumerate() {
        std::fs::write(temp.path().join(name), [index as u8; 6]).unwrap();
    }
    let (tools, concurrency) = counted_tool("write", 4);
    tools
        .register_resolved(
            hya_core::kernel::tools::standard_registry()
                .resolve("edit")
                .unwrap(),
            &[],
            None,
        )
        .unwrap();
    let mut calls: Vec<_> = names
        .into_iter()
        .map(|path| model_call("write", json!({"path": path, "content": "changed"})))
        .collect();
    // These reads of the prior version require the initial write receipts to
    // release their reservations, so the edits exercise a later budget load.
    calls.extend(["a", "b"].map(|path| {
        model_call(
            "edit",
            json!({
                "path": path, "old": "changed", "new": "edited",
            }),
        )
    }));
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        calls,
        hya_tool::PermissionRuleSpec {
            allow: vec!["Edit(*)".into(), "Write(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let store = engine.store();
    let mut tx = store.begin_transaction().await.unwrap();
    // Materialize the real cap minus one six-byte snapshot. SQLite generates the
    // seed payloads in place so the test does not allocate a 256 MiB input buffer.
    let full_blobs = MAX_SESSION_BLOB_BYTES / MAX_FILE_BYTES - 1;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < ?) \
         INSERT INTO file_blob SELECT ?, printf('seed-%d', i), ?, zeroblob(?) FROM n",
    )
    .bind(full_blobs as i64)
    .bind(session.storage_key())
    .bind(MAX_FILE_BYTES as i64)
    .bind(MAX_FILE_BYTES as i64)
    .execute(&mut *tx)
    .await
    .unwrap();
    let tail = (MAX_FILE_BYTES - 6) as usize;
    tx.put_file_blob(session, "seed-tail", &vec![0; tail])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        store.file_blob_bytes(session).await.unwrap(),
        MAX_SESSION_BLOB_BYTES - 6
    );
    cap(&engine, 4);
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let peak = concurrency.peak.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(peak, 4);
    let replay = engine.replay(session).await.unwrap();
    let states: Vec<_> = replay
        .iter()
        .filter_map(|entry| {
            if let Event::FilesChanged { files, .. } = &entry.event {
                Some(files)
            } else {
                None
            }
        })
        .flatten()
        .map(|file| &file.before)
        .collect();
    assert_eq!(states.len(), 6);
    let stored = states
        .iter()
        .filter(|state| matches!(state, FileState::Stored { size: 6, .. }))
        .count();
    let omitted = states
        .iter()
        .filter(|state| {
            matches!(state,
                FileState::Omitted { reason, .. } if reason == "session_cap"
            )
        })
        .count();
    assert_eq!((stored, omitted), (1, 5));
    let final_bytes = store.file_blob_bytes(session).await.unwrap();
    assert_eq!(final_bytes, MAX_SESSION_BLOB_BYTES);
    eprintln!(
        "parallel_writes={peak} calls={} retained={stored} cap_omitted={omitted} committed_bytes={final_bytes}",
        states.len(),
    );
}

#[tokio::test]
async fn parallel_step_matches_serial_results_and_revert_for_seeded_paths() {
    use hya_native_v3_wire::domain::ToolPartState;
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    for seed in [17u64, 249, 1091] {
        let mut reference = None;
        for capacity in [1, 8] {
            let temp = TestDir::new();
            let root = temp.path();
            std::fs::create_dir(root.join("dir")).unwrap();
            std::fs::write(root.join("a"), "initial").unwrap();
            std::fs::write(root.join("dir/b"), "initial").unwrap();
            std::fs::hard_link(root.join("a"), root.join("hard-a")).unwrap();
            symlink(root.join("dir/b"), root.join("alias-b")).unwrap();
            let paths = ["a", "hard-a", "dir/b", "alias-b", "new/child"];
            let mut random = seed;
            let calls = (0..72)
                .map(|index| {
                    random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let path = paths[((random >> 32) as usize) % paths.len()];
                    match index % 9 {
                        0 => model_call("read", json!({"path": "dir"})),
                        1 => model_call("grep", json!({"pattern": "value", "path": "."})),
                        2..=4 => model_call("read", json!({"path": path})),
                        _ => model_call(
                            "write",
                            json!({"path": path, "content": format!("value-{index}")}),
                        ),
                    }
                })
                .collect();
            let (engine, session, agent, mut asks) = permission_fixture(
                root,
                hya_core::kernel::tools::standard_registry(),
                calls,
                hya_tool::PermissionRuleSpec {
                    allow: vec!["Read(*)".into(), "Edit(*)".into(), "Write(*)".into()],
                    ..Default::default()
                },
            )
            .await;
            cap(&engine, capacity);
            engine
                .admit_user_prompt(session, "go".into())
                .await
                .unwrap();
            let mut turn =
                std::pin::pin!(engine.run_turn(session, &agent, CancellationToken::new()));
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                tokio::select! {
                    result = &mut turn => result.unwrap(),
                    Some(ask) = asks.recv() => panic!("unexpected permission ask: {:?}", ask.action),
                }
            }).await.unwrap();
            let projection = engine
                .store()
                .read_projection_shared(session)
                .await
                .unwrap();
            let outputs: Vec<_> = projection
                .session
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .filter_map(|part| match part {
                    hya_native_v3_wire::domain::PartProjection::Tool { state, .. } => {
                        Some(match state {
                            ToolPartState::Completed { output, .. } => {
                                output.to_string().replace(root.to_str().unwrap(), "<root>")
                            }
                            ToolPartState::Error { message, .. } => message.clone(),
                            _ => panic!("tool did not reach a terminal state: {state:?}"),
                        })
                    }
                    _ => None,
                })
                .collect();
            let mut history = BTreeMap::<_, Vec<_>>::new();
            for record in projection
                .session
                .messages
                .iter()
                .flat_map(|message| &message.file_changes)
            {
                history
                    .entry(
                        std::path::Path::new(&record.path)
                            .strip_prefix(root)
                            .unwrap()
                            .to_path_buf(),
                    )
                    .or_default()
                    .push(record.before.clone());
            }
            let read_files = || paths.map(|path| std::fs::read(root.join(path)).ok());
            let final_files = read_files();
            engine
                .revert_session(session, crate::engine::RevertTarget::LastUserMessage)
                .await
                .unwrap();
            let reverted = read_files();
            engine.unrevert_session(session).await.unwrap();
            let unreverted = read_files();
            let result = (outputs, history, final_files, reverted, unreverted);
            if let Some(expected) = &reference {
                assert_eq!(&result, expected, "seed {seed}");
            } else {
                reference = Some(result);
            }
        }
    }
}

#[tokio::test]
async fn parallel_step_failure_is_local_and_successful_end_tool_halts_later_calls() {
    struct EndingTool;

    impl Tool for EndingTool {
        fn name(&self) -> &str {
            "finish"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new(self.name()),
                ..ProbeTool.schema()
            }
        }
        fn ends_turn(&self) -> bool {
            true
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move { ProbeTool.execute(ctx, input).await })
        }
    }
    use hya_tool::ToolPermission;
    let temp = TestDir::new();
    let tools = hya_tool::ToolRegistry::default();
    tools
        .register_with_permission(Arc::new(ProbeTool), ToolPermission::ReadOnly)
        .unwrap();
    tools
        .register_with_permission(Arc::new(EndingTool), ToolPermission::ReadOnly)
        .unwrap();
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        vec![
            model_call("probe", json!({"fail": true})),
            model_call("probe", json!({})),
            model_call("finish", json!({})),
            model_call("probe", json!({})),
            model_call(
                "todo",
                json!({"op": "add", "items": [{"content": "unstarted"}]}),
            ),
        ],
        Default::default(),
    )
    .await;
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let events = engine.replay(session).await.unwrap();
    let requested: Vec<_> = events
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::ToolCallRequested { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    let successful: Vec<_> = events
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::ToolResult { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    assert_eq!(requested.len(), 5);
    assert_eq!(successful, requested[1..3]);
    assert_eq!(
        events
            .iter()
            .filter(|entry| matches!(&entry.event, Event::ToolError { .. }))
            .count(),
        3
    );
    assert!(
        events
            .iter()
            .all(|entry| !matches!(&entry.event, Event::TodosUpdated { .. }))
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn parallel_step_cancellation_reaps_bash_and_terminalizes_all_requested_calls() {
    use std::time::Duration;

    let temp = TestDir::new();
    let db = temp.path().join("turn.db");
    let store = hya_store::SessionStore::connect(db.to_str().unwrap())
        .await
        .unwrap();
    let (engine, session, agent, mut asks) = permission_fixture_on(
        store,
        temp.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![
            model_call(
                "bash",
                json!({"command": "sleep 60 & child=$!; echo $$ $child > pid; wait $child"}),
            ),
            model_call("write", json!({"path": "unstarted", "content": "wrong"})),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Bash(*)".into(), "Edit(*)".into(), "Write(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let cancel = CancellationToken::new();
    let turn = engine.run_turn(session, &agent, cancel.clone());
    let pid = async {
        loop {
            if let Ok(text) = tokio::fs::read_to_string(temp.path().join("pid")).await {
                let pids: Vec<_> = text
                    .split_whitespace()
                    .flat_map(str::parse::<u32>)
                    .collect();
                if let [shell, child] = pids.as_slice() {
                    cancel.cancel();
                    break (*shell, *child);
                }
            }
            tokio::select! {
                Some(ask) = asks.recv() => {
                    ask.reply.send(hya_tool::Decision::AllowOnce).unwrap();
                }
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    };
    let (outcome, pid) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(turn, pid) })
            .await
            .unwrap();
    assert_eq!(
        outcome.unwrap(),
        hya_native_v3_wire::domain::FinishReason::Cancelled
    );
    let (shell, child) = pid;
    assert!(!std::path::Path::new(&format!("/proc/{shell}")).exists());
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{child}/stat")) {
        assert!(stat.rsplit_once(") ").unwrap().1.starts_with('Z'), "{stat}");
    }
    assert!(!temp.path().join("unstarted").exists());
    drop(engine);
    let reopened = hya_store::SessionStore::connect_read_only(db.to_str().unwrap())
        .await
        .unwrap();
    let events = reopened.replay(session).await.unwrap();
    let requests: Vec<_> = events
        .iter()
        .filter_map(|entry| match entry.event {
            Event::ToolCallRequested { call, .. } => Some(call),
            _ => None,
        })
        .collect();
    let errors: Vec<_> = events
        .iter()
        .filter_map(|entry| match entry.event {
            Event::ToolError { call, .. } => Some(call),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests, errors);
}

#[tokio::test]
#[ignore = "file-backed timing probe; run separately in release mode"]
async fn parallel_step_2560_noop_latency_and_commits() {
    use super::super::super::roots::SessionWorkspace;
    use super::{GateCtx, ToolState, TurnToolGate};
    use hya_core::kernel::ToolCall;
    use hya_native_v3_wire::domain::{MessageId, PartId, ToolCallId};

    use hya_native_v3_wire::domain::bench::phase;
    const CALLS: usize = 2560;
    phase::set_enabled(true);
    for run in 0..3 {
        for capacity in [1, 8] {
            let temp = TestDir::new();
            let tools = hya_tool::ToolRegistry::default();
            tools
                .register_with_permission(Arc::new(ProbeTool), hya_tool::ToolPermission::ReadOnly)
                .unwrap();
            let store =
                hya_store::SessionStore::connect(temp.path().join("turn.db").to_str().unwrap())
                    .await
                    .unwrap();
            let engine = SessionEngine::new(
                store,
                Arc::new(ProviderRouter::new()),
                crate::test_support::runtime(tools),
                PermissionPlane::new(PermissionRules::default()).0,
                EventBus::default(),
            );
            cap(&engine, capacity);
            let (session, mut agent) = root_session(&engine, "hya-main").await;
            agent.workdir = temp.path().to_path_buf();
            let binding = engine.runtime.bind_turn(&agent.workdir).unwrap();
            let policy = engine
                .agent_resource_policy_for_binding(&binding, agent.name.as_str())
                .unwrap();
            let resources = binding.compile_agent_resources(&policy).unwrap();
            let message = MessageId::new();
            let calls: Vec<_> = (0..CALLS)
                .map(|_| ToolCall {
                    part: PartId::new(),
                    call: ToolCallId::new(),
                    name: "probe".into(),
                    input: json!({}),
                    raw_input: None,
                })
                .collect();
            let requests = calls
                .iter()
                .map(|call| Event::ToolCallRequested {
                    session,
                    message,
                    part: call.part,
                    call: call.call,
                    name: ToolName::new("probe"),
                    input: call.input.clone(),
                    provider_data: None,
                })
                .collect();
            engine
                .emit_batch_for_actor(None, session, requests)
                .await
                .unwrap();
            let groups = || engine.store().write_queue_metrics().unwrap().writer_groups;
            let before = groups();
            let emit_count = || phase::snapshot()[phase::EMIT_RESULT].0;
            let emits_before = emit_count();
            let started = std::time::Instant::now();
            TurnToolGate {
                ctx: GateCtx {
                    engine: &engine,
                    session,
                    message,
                    binding: &binding,
                    resources: &resources,
                    agents: &Arc::from([]),
                    agent: &agent,
                    external_dirs: &[],
                    workspace: &SessionWorkspace {
                        roots: vec![agent.workdir.clone()],
                        grant_scope: hya_tool::GrantScope::Session(session),
                    },
                    actor_claim: None,
                    guidance: &None,
                    cancel: &CancellationToken::new(),
                    parent_session: None,
                    offered: &resources.tool_schemas(),
                    depth: 0,
                    own_call: false,
                },
                state: &mut ToolState::default(),
                nested_engine: &mut None,
            }
            .execute_step(calls, Vec::new(), true)
            .await
            .unwrap();
            let elapsed = started.elapsed();
            let commits = groups() - before;
            let batches = emit_count() - emits_before;
            assert_eq!(
                engine
                    .replay(session)
                    .await
                    .unwrap()
                    .iter()
                    .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
                    .count(),
                CALLS
            );
            assert_eq!(batches, (CALLS as u64).div_ceil(u64::from(capacity)));
            eprintln!(
                "run {}: cap {capacity}, {elapsed:?}, {batches} result batches, {commits} total writer groups",
                run + 1
            );
        }
    }
}

#[tokio::test]
async fn yielded_bash_allows_followup_tail_and_kill_in_its_workspace() {
    use std::time::Duration;

    let temp = TestDir::new();
    let (engine, session, agent, mut asks) = permission_fixture(
        temp.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![
            model_call(
                "bash",
                json!({
                    "command": "echo $$ > pgid; echo ready > output; exec sleep 60",
                    "timeout": 1
                }),
            ),
            model_call(
                "bash",
                json!({
                    "command": "tail -n 1 output; kill -- -$(cat pgid)"
                }),
            ),
        ],
        Default::default(),
    )
    .await;
    let cancel = CancellationToken::new();
    let _cleanup = cancel.clone().drop_guard();
    tokio::time::timeout(Duration::from_secs(8), async {
        let turn = engine.run_turn(session, &agent, cancel);
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result = &mut turn => { result.unwrap(); break; }
                Some(ask) = asks.recv() => { ask.reply.send(hya_tool::Decision::AllowOnce).unwrap(); }
            }
        }
    }).await.unwrap();

    let log = engine.replay(session).await.unwrap();
    let outputs: Vec<_> = log
        .iter()
        .filter_map(|envelope| match &envelope.event {
            Event::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0]["metadata"]["stillRunning"], true);
    assert_eq!(outputs[1]["exit_code"], 0);
    assert!(outputs[1]["output"].as_str().unwrap().contains("ready"));
    let exit = outputs[0]["metadata"]["exitPath"].as_str().unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(value) = tokio::fs::read_to_string(exit).await {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(exit.trim(), "143");
}

#[tokio::test]
async fn parallel_step_runs_independent_read_before_approval_and_updates_parts_in_place() {
    use hya_native_v3_wire::domain::PartProjection;

    let temp = TestDir::new();
    std::fs::write(temp.path().join("target"), "old").unwrap();
    std::fs::write(temp.path().join("independent"), "independent").unwrap();
    let (engine, session, agent, mut asks) = permission_fixture(
        temp.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![
            model_call("write", json!({"path": "target", "content": "updated"})),
            model_call("read", json!({"path": "target"})),
            model_call("read", json!({"path": "independent"})),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Read(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let mut live = engine.bus().subscribe();
    let client = async {
        let ask = asks.recv().await.unwrap();
        loop {
            if let Event::ToolResult { output, .. } = &live.recv().await.unwrap().event {
                assert_eq!(output["output"], "independent");
                break;
            }
        }
        ask.reply.send(hya_tool::Decision::AllowOnce).unwrap();
    };
    let (finish, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            client
        )
    })
    .await
    .unwrap();
    finish.unwrap();

    let replay = engine.replay(session).await.unwrap();
    let requests: Vec<_> = replay
        .iter()
        .filter_map(|entry| match entry.event {
            Event::ToolCallRequested { call, .. } => Some(call),
            _ => None,
        })
        .collect();
    let results: Vec<_> = replay
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::ToolResult { call, output, .. } => Some((*call, output)),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        results.iter().map(|(call, _)| *call).collect::<Vec<_>>(),
        [requests[2], requests[0], requests[1]]
    );
    assert_eq!(results[2].1["output"], "updated");
    let projection = engine
        .store()
        .read_projection_shared(session)
        .await
        .unwrap();
    let parts: Vec<_> = projection
        .session
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            PartProjection::Tool { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    assert_eq!(parts, requests);
}

#[tokio::test]
async fn cancelled_blocking_write_finishes_before_conflicting_read() {
    use hya_core::kernel::tools::blocking_mutation;
    use hya_tool::{
        ResolvedTool, ToolPermission,
        effects::{EffectClass, Exclusivity, ToolCallEffects},
    };

    struct DelayedWrite {
        entered: Arc<tokio::sync::Notify>,
        resume: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Tool for DelayedWrite {
        fn name(&self) -> &str {
            "write"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: self.name().into(),
                ..ProbeTool.schema()
            }
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let path = ctx.workdir.join("a");
                let entered = self.entered.clone();
                let resume = self.resume.lock().unwrap().take().unwrap();
                blocking_mutation::spawn(move || -> Result<Value, ToolError> {
                    entered.notify_one();
                    resume
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    std::fs::write(path, "updated")?;
                    Ok(json!({}))
                })
                .await
                .unwrap()
            })
        }
    }

    let temp = TestDir::new();
    std::fs::write(temp.path().join("a"), "original").unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let (release, resume) = std::sync::mpsc::channel();
    let tools = hya_tool::ToolRegistry::default();
    tools
        .register_resolved(
            ResolvedTool::new(
                Arc::new(DelayedWrite {
                    entered: entered.clone(),
                    resume: Mutex::new(Some(resume)),
                }),
                ToolPermission::ReadOnly,
            )
            .with_effects(Arc::new(|_, root| {
                ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                    .with_path(root, Some("a"), false, true)
            })),
            &[],
            None,
        )
        .unwrap();
    let (writer, writer_session, writer_agent, _) = permission_fixture(
        temp.path(),
        tools,
        vec![model_call(
            "write",
            json!({"path": "a", "content": "updated"}),
        )],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Edit(*)".into(), "Write(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let (reader, reader_session, reader_agent, _) = permission_fixture(
        temp.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![model_call("read", json!({"path": "a"}))],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Read(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let cancel = CancellationToken::new();
    let mut writing =
        std::pin::pin!(writer.run_turn(writer_session, &writer_agent, cancel.clone()));
    let mut reading =
        std::pin::pin!(reader.run_turn(reader_session, &reader_agent, CancellationToken::new()));
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            () = entered.notified() => {}
            result = &mut writing => panic!("writer finished before reaching blocking work: {result:?}"),
        }
        cancel.cancel();
        assert!(futures::poll!(&mut writing).is_pending());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), &mut reading).await.is_err());
        release.send(()).unwrap();
        let (written, read) = tokio::join!(writing, reading);
        assert_eq!(written.unwrap(), hya_native_v3_wire::domain::FinishReason::Cancelled);
        read.unwrap();
    }).await.unwrap();
    let replay = reader.replay(reader_session).await.unwrap();
    assert!(replay.iter().any(|entry| matches!(&entry.event, Event::ToolResult { output, .. } if output["output"] == "updated")));
}

#[tokio::test]
async fn bounded_writer_can_delegate_reads_and_writes_on_its_own_path() {
    use hya_tool::{ResolvedTool, ToolPermission};
    struct OuterWrite;
    impl Tool for OuterWrite {
        fn name(&self) -> &str {
            "outer_write"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: self.name().into(),
                ..ProbeTool.schema()
            }
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let before = ctx
                    .nested
                    .call("read", json!({"path": input["path"]}))
                    .await?;
                ctx.nested.call("write", input).await?;
                Ok(before)
            })
        }
    }
    let temp = TestDir::new();
    std::fs::write(temp.path().join("a"), "original").unwrap();
    let tools = hya_core::kernel::tools::standard_registry();
    let write = tools.resolve("write").unwrap();
    tools
        .register_resolved(
            ResolvedTool::new(Arc::new(OuterWrite), ToolPermission::Tool)
                .with_effects(Arc::new(move |input, root| write.call_effects(input, root))),
            &[],
            None,
        )
        .unwrap();
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        vec![model_call(
            "outer_write",
            json!({"path": "a", "content": "updated"}),
        )],
        hya_tool::PermissionRuleSpec {
            allow: vec![
                "Tool(outer_write)".into(),
                "Read(*)".into(),
                "Edit(*)".into(),
                "Write(*)".into(),
            ],
            ..Default::default()
        },
    )
    .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(temp.path().join("a")).unwrap(),
        "updated"
    );
    assert!(engine.replay(session).await.unwrap().iter().any(|entry| matches!(&entry.event, Event::ToolResult { output, .. } if output["output"] == "original")));
}

#[tokio::test]
async fn cross_session_retarget_refreshes_parked_read_before_later_write() {
    use hya_tool::{
        ResolvedTool, ToolPermission,
        effects::{EffectClass, Exclusivity, ToolCallEffects},
    };
    use std::os::unix::fs::symlink;
    struct Retarget {
        held: Arc<tokio::sync::Notify>,
        prepared: Arc<tokio::sync::Notify>,
    }
    impl Tool for Retarget {
        fn name(&self) -> &str {
            "retarget"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: self.name().into(),
                ..ProbeTool.schema()
            }
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            _: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                self.held.notify_one();
                self.prepared.notified().await;
                std::fs::remove_file(ctx.workdir.join("link"))?;
                symlink("b", ctx.workdir.join("link"))?;
                Ok(json!({}))
            })
        }
    }

    let temp = TestDir::new();
    std::fs::write(temp.path().join("a"), "first").unwrap();
    std::fs::write(temp.path().join("b"), "second").unwrap();
    symlink("a", temp.path().join("link")).unwrap();
    let held = Arc::new(tokio::sync::Notify::new());
    let prepared = Arc::new(tokio::sync::Notify::new());
    let foreign_tools = hya_tool::ToolRegistry::default();
    foreign_tools
        .register_resolved(
            ResolvedTool::new(
                Arc::new(Retarget {
                    held: held.clone(),
                    prepared: prepared.clone(),
                }),
                ToolPermission::ReadOnly,
            )
            .with_effects(Arc::new(|_, _| {
                ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Exclusive)
            })),
            &[],
            None,
        )
        .unwrap();
    let (foreign, fs, fa, _) = permission_fixture(
        temp.path(),
        foreign_tools,
        vec![model_call("retarget", json!({}))],
        Default::default(),
    )
    .await;
    let writer_waiting = Arc::new(tokio::sync::Notify::new());
    let tools = hya_core::kernel::tools::standard_registry();
    let write = tools.resolve("write").unwrap();
    tools.remove("write");
    let classified = std::sync::atomic::AtomicUsize::new(0);
    let ready = writer_waiting.clone();
    tools
        .register_resolved(
            write.clone().with_effects(Arc::new(move |input, workdir| {
                // The first classification prepares the step. The second occurs
                // when the candidate tries to reserve behind the foreign tool.
                if classified.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                    ready.notify_one();
                }
                write.call_effects(input, workdir)
            })),
            &[],
            None,
        )
        .unwrap();
    let (engine, session, agent, mut asks) = permission_fixture(
        temp.path(),
        tools,
        vec![
            model_call("read", json!({"path": "link"})),
            model_call("write", json!({"path": "b", "content": "updated"})),
        ],
        hya_tool::PermissionRuleSpec {
            ask: vec!["Read(*)".into()],
            allow: vec!["Edit(*)".into(), "Write(*)".into()],
            ..Default::default()
        },
    )
    .await;
    let mut mutation = std::pin::pin!(foreign.run_turn(fs, &fa, CancellationToken::new()));
    let mut turn = std::pin::pin!(engine.run_turn(session, &agent, CancellationToken::new()));
    let mut live = engine.bus().subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            () = held.notified() => {}
            result = &mut mutation => panic!("foreign tool ended early: {result:?}"),
        }
        let initial = tokio::select! {
            ask = asks.recv() => ask.unwrap(),
            result = &mut turn => panic!("read did not park: {result:?}"),
        };
        tokio::select! {
            result = &mut turn => panic!("write did not wait for the foreign reservation: {result:?}"),
            () = writer_waiting.notified() => {}
        }
        prepared.notify_one();
        mutation.await.unwrap();
        let completed = async {
            loop {
                if matches!(live.recv().await.unwrap().event, Event::ToolResult { .. }) {
                    break;
                }
            }
        };
        tokio::select! {
            result = &mut turn => panic!("turn ran ahead of approval: {result:?}"),
            outcome = tokio::time::timeout(std::time::Duration::from_millis(100), completed) => {
                assert!(outcome.is_err(), "write ran ahead of the parked read");
            }
        }
        assert_eq!(std::fs::read_to_string(temp.path().join("b")).unwrap(), "second");
        initial.reply.send(hya_tool::Decision::AllowOnce).unwrap();
        loop {
            tokio::select! {
                result = &mut turn => { result.unwrap(); break; }
                Some(ask) = asks.recv() => { ask.reply.send(hya_tool::Decision::AllowOnce).unwrap(); }
            }
        }
    }).await.unwrap();
    let outputs: Vec<_> = engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry.event {
            Event::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0]["output"], "second");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("b")).unwrap(),
        "updated"
    );
}

#[tokio::test]
async fn bash_reservation_does_not_block_an_unrelated_project() {
    use std::time::Duration;

    let a = TestDir::new();
    let b = TestDir::new();
    std::fs::write(b.path().join("target"), "from project b").unwrap();
    let (first, sa, aa, mut asks_a) = permission_fixture(
        a.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![model_call(
            "bash",
            json!({
                "command": "touch started; while [ ! -e go ]; do sleep 0.01; done"
            }),
        )],
        Default::default(),
    )
    .await;
    let (second, sb, ab, mut asks_b) = permission_fixture(
        b.path(),
        hya_core::kernel::tools::standard_registry(),
        vec![
            model_call("read", json!({"path": "target"})),
            model_call("grep", json!({"path": ".", "pattern": "project b"})),
            model_call("bash", json!({"command": "echo second"})),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Read(*)".into(), "Bash(echo *)".into()],
            ..Default::default()
        },
    )
    .await;
    let cancel = CancellationToken::new();
    let _cleanup = cancel.clone().drop_guard();
    let other = async {
        while !a.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let turn = second.run_turn(sb, &ab, CancellationToken::new());
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result = &mut turn => { result.unwrap(); break; }
                Some(ask) = asks_b.recv() => { ask.reply.send(hya_tool::Decision::AllowOnce).unwrap(); }
            }
        }
        let log = second.replay(sb).await.unwrap();
        assert_eq!(
            log.iter()
                .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
                .count(),
            3
        );
        std::fs::write(a.path().join("go"), "").unwrap();
    };
    let turn = first.run_turn(sa, &aa, cancel);
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::pin!(turn, other);
        let mut other_done = false;
        loop {
            tokio::select! {
                result = &mut turn => { result.unwrap(); assert!(other_done); break; }
                () = &mut other, if !other_done => other_done = true,
                Some(ask) = asks_a.recv() => { ask.reply.send(hya_tool::Decision::AllowOnce).unwrap(); }
            }
        }
    }).await.unwrap();
}

#[tokio::test]
async fn cross_parent_nested_reservation_cycle_fails_one_call_and_releases_the_other() {
    use hya_tool::{
        ResolvedTool, ToolPermission,
        effects::{EffectClass, Exclusivity, ToolCallEffects},
    };

    struct CrossRead(tokio::sync::Barrier);
    impl Tool for CrossRead {
        fn name(&self) -> &str {
            "cross_read"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: self.name().into(),
                ..ProbeTool.schema()
            }
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                self.0.wait().await;
                ctx.nested
                    .call("read", json!({"path": input["other"]}))
                    .await
            })
        }
    }
    let temp = TestDir::new();
    std::fs::write(temp.path().join("a"), "a").unwrap();
    std::fs::write(temp.path().join("b"), "b").unwrap();
    let tools = hya_core::kernel::tools::standard_registry();
    tools
        .register_resolved(
            ResolvedTool::new(
                Arc::new(CrossRead(tokio::sync::Barrier::new(2))),
                ToolPermission::ReadOnly,
            )
            .with_effects(Arc::new(|input, root| {
                ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                    .with_path(root, input["path"].as_str(), false, true)
            })),
            &[],
            None,
        )
        .unwrap();
    let (engine, session, agent, _) = permission_fixture(
        temp.path(),
        tools,
        vec![
            model_call("cross_read", json!({"path": "a", "other": "b"})),
            model_call("cross_read", json!({"path": "b", "other": "a"})),
        ],
        hya_tool::PermissionRuleSpec {
            allow: vec!["Read(*)".into()],
            ..Default::default()
        },
    )
    .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let log = engine.replay(session).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
            .count(),
        1
    );
    assert!(log.iter().any(|entry| matches!(&entry.event, Event::ToolError { message_text, .. } if message_text.contains("nested tool would deadlock on workspace reservations"))));
}
