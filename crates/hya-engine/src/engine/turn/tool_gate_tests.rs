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

pub(super) const BUNDLE: &str = "test/staged";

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
pub(super) struct StagingHook {
    pub(super) host: Arc<dyn HostRuntime>,
    pub(super) bus: EventBus,
    pub(super) callbacks: Arc<Mutex<Vec<bool>>>,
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
) -> (hya_proto::SessionId, AgentSpec) {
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
    assert!(engine.staged_events.lock().unwrap().is_empty());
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
    assert!(engine.staged_events.lock().unwrap().is_empty());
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

#[tokio::test]
async fn step_hooks_finish_before_decision_and_prompt_uses_rewritten_path() {
    use hya_runtime_abi::{NativeToolBeforeInput, NativeToolBeforeOutcome};
    use hya_tool::{Action, Decision, PermissionPolicy, PermissionRuleSpec, Resource};

    struct RewritePath {
        outside: String,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    #[async_trait]
    impl NativeHook for RewritePath {
        fn id(&self) -> &str {
            "rewrite-path"
        }

        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ToolExecuteBefore]
        }

        async fn tool_execute_before(
            &self,
            input: NativeToolBeforeInput,
        ) -> Result<NativeToolBeforeOutcome, HostError> {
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
        }
    }

    let outside =
        std::env::temp_dir().join(format!("hya-hook-step-{}", hya_proto::SessionId::new()));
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
        assert_eq!(*seen.lock().unwrap(), [before, vetoed]);
        assert_eq!(*effect_inputs.lock().unwrap(), [json!({"path": path})]);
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
                        hya_proto::PartProjection::Tool {
                            call, state: hya_proto::ToolPartState::Running { input }, ..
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
        let path =
            std::env::temp_dir().join(format!("hya-step-recheck-{}", hya_proto::SessionId::new()));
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
    hya_proto::SessionId,
    AgentSpec,
    tokio::sync::mpsc::UnboundedReceiver<hya_tool::AskRequest>,
) {
    let provider = FakeProvider::scripted_turns(vec![calls, vec![FakeStep::Text("done".into())]]);
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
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

    #[async_trait]
    impl Tool for Retarget {
        fn name(&self) -> &str {
            "retarget"
        }
        fn schema(&self) -> ToolSchema {
            ProbeTool.schema()
        }
        async fn execute(&self, ctx: &ToolCtx, _: Value) -> Result<Value, ToolError> {
            let link = ctx.workdir.join("link");
            std::fs::remove_file(&link)?;
            symlink(&self.target, link)?;
            Ok(json!("retargeted"))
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
    #[async_trait]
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
        async fn execute(&self, ctx: &ToolCtx, _: Value) -> Result<Value, ToolError> {
            ctx.permission
                .assert(Action::Mcp, Resource::Command(BRIDGE.into()))
                .await?;
            Ok(json!("found"))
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
    use hya_runtime_abi::{NativeToolBeforeInput, NativeToolBeforeOutcome};
    struct SeeTodos {
        engine: SessionEngine,
        seen: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl NativeHook for SeeTodos {
        fn id(&self) -> &str {
            "see-todos"
        }
        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ToolExecuteBefore]
        }
        async fn tool_execute_before(
            &self,
            input: NativeToolBeforeInput,
        ) -> Result<NativeToolBeforeOutcome, HostError> {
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

    #[async_trait]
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
        async fn execute(&self, _: &ToolCtx, _: Value) -> Result<Value, ToolError> {
            std::fs::write(&self.0, "mutation")?;
            Ok(json!("marked"))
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
