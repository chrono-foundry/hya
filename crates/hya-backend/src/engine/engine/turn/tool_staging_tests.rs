#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use hya_code_mode::{CodeModeConfig, CodeModeTool};
use hya_native_v3_wire::domain::{
    Envelope, Event, MessageId, PartId, SessionId, ToolCallId, ToolName, ToolSchema,
};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_tool::effects::ToolCallEffects;
use hya_tool::host_runtime::{
    HookPoint, HostError, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
    NativeToolResult,
};
use hya_tool::{
    PermissionPlane, PermissionRules, ResolvedTool, Tool, ToolCtx, ToolError, ToolPermission,
};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

use super::tests::{StagingHook, engine, root_session};
use super::{GateCtx, ToolCall, ToolState, TurnToolGate};
use crate::core::CoreError;
use crate::engine::EventBus;
use crate::engine::engine::{AgentSpec, SessionEngine, roots::SessionWorkspace};
use futures::future::BoxFuture;

const BUNDLE: &str = "test/per-call";

struct ParallelProbe {
    name: &'static str,
    engine: OnceLock<SessionEngine>,
    callbacks: Arc<Mutex<Vec<(ToolCallId, u8)>>>,
    overlap: Barrier,
    cross_target: OnceLock<SessionId>,
}

impl ParallelProbe {
    fn stage(
        &self,
        engine: &SessionEngine,
        session: SessionId,
        target: SessionId,
        call: ToolCallId,
        ordinal: u8,
    ) -> Result<(), HostError> {
        let callbacks = Arc::clone(&self.callbacks);
        engine.stage_extension_event(
            session,
            target,
            BUNDLE,
            "staged",
            json!({"call": call, "ordinal": ordinal}),
            Some(Box::new(move || {
                callbacks.lock().unwrap().push((call, ordinal))
            })),
        )
    }

    fn engine(&self) -> &SessionEngine {
        self.engine.get().unwrap()
    }
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl Tool for ParallelProbe {
    fn name(&self) -> &str {
        self.name
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: self.name().into(),
            description: "Test parallel staging".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        ctx: &'life1 ToolCtx,
        input: Value,
    ) -> BoxFuture<'async_trait, Result<Value, ToolError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.execute_body(ctx, input)
    }
}

impl ParallelProbe {
    fn execute_body<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let call = ctx.operation.source_tool_call_id();
            let session = ctx.session.unwrap();
            self.stage(self.engine(), session, session, call, 0)
                .map_err(|err| ToolError::Other(err.to_string()))?;
            self.overlap.wait().await;
            Ok(json!({"call": call, "label": input["label"]}))
        })
    }
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl NativeHook for ParallelProbe {
    fn id(&self) -> &str {
        "parallel-probe"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }

    fn tool_execute_after<'life0, 'async_trait>(
        &'life0 self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'async_trait, Result<NativeToolAfterOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.tool_execute_after_body(input)
    }
}

impl ParallelProbe {
    fn tool_execute_after_body<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            if input.tool == self.name() {
                let engine = self.engine();
                self.stage(engine, input.session, input.session, input.call, 1)?;
                self.stage(
                    engine,
                    input.session,
                    *self.cross_target.get().unwrap(),
                    input.call,
                    2,
                )?;
            }
            Ok(NativeToolAfterOutcome::Continue {
                result: input.result,
            })
        })
    }
}

async fn probe_engine(
    name: &'static str,
    provider: FakeProvider,
    config: Option<CodeModeConfig>,
) -> (SessionEngine, Arc<ParallelProbe>) {
    let probe = Arc::new(ParallelProbe {
        name,
        engine: OnceLock::new(),
        callbacks: Arc::default(),
        overlap: Barrier::new(2),
        cross_target: OnceLock::new(),
    });
    let tools = hya_tool::ToolRegistry::default();
    // Each probe only stages its own operation's records during its body.
    tools
        .register_resolved(
            ResolvedTool::new(probe.clone(), ToolPermission::Tool)
                .with_effects(Arc::new(|_, _| ToolCallEffects::read_only())),
            &[],
            None,
        )
        .unwrap();
    if let Some(config) = config {
        tools.register(Arc::new(CodeModeTool::new(config))).unwrap();
    }
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::engine::test_support::runtime(tools),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    );
    probe.engine.set(engine.clone()).ok().unwrap();
    (engine, probe)
}

async fn assert_isolated_batches(
    engine: &SessionEngine,
    session: SessionId,
    probe: &ParallelProbe,
    transcript: bool,
) -> Vec<ToolCallId> {
    let log = engine.replay(session).await.unwrap();
    let mut seen = Vec::new();
    for (i, env) in log.iter().enumerate() {
        let Event::Extension {
            bundle,
            kind,
            payload,
            ..
        } = &env.event
        else {
            continue;
        };
        if bundle != BUNDLE || kind != "staged" || payload["ordinal"] != 0 {
            continue;
        }
        let call: ToolCallId = serde_json::from_value(payload["call"].clone()).unwrap();
        if transcript {
            assert!(
                matches!(&log[i - 1].event, Event::ToolResult { call: owner, .. } if *owner == call)
            );
        }
        let next = &log[i + 1];
        assert_eq!(next.seq.0, env.seq.0 + 1);
        assert!(
            matches!(&next.event, Event::Extension { bundle, payload, .. }
            if bundle == BUNDLE && *payload == json!({"call": call, "ordinal": 1}))
        );
        seen.extend([(call, 0), (call, 1), (call, 2)]);
    }
    assert_eq!(seen.len(), 6);
    assert_ne!(seen[0].0, seen[3].0);
    assert_eq!(*probe.callbacks.lock().unwrap(), seen);
    let cross_target = *probe.cross_target.get().unwrap();
    let cross_events: Vec<_> = engine
        .replay(cross_target)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|env| match env.event {
            Event::Extension {
                session,
                bundle,
                payload,
                ..
            } if bundle == BUNDLE => {
                assert_eq!(session, cross_target);
                Some(payload)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        cross_events,
        vec![
            json!({"call": seen[0].0, "ordinal": 2}),
            json!({"call": seen[3].0, "ordinal": 2}),
        ]
    );
    assert!(engine.staged_events.lock().unwrap().is_empty());
    vec![seen[0].0, seen[3].0]
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_probe(
    engine: &SessionEngine,
    session: SessionId,
    agent: &AgentSpec,
    message: MessageId,
    call: ToolCallId,
    name: &str,
    label: &str,
    cancel: &CancellationToken,
) -> Result<(bool, Option<String>), CoreError> {
    let binding = engine.runtime.bind_turn(&agent.workdir).unwrap();
    let policy = engine
        .agent_resource_policy_for_binding(&binding, agent.name.as_str())
        .unwrap();
    let resources = binding.compile_agent_resources(&policy).unwrap();
    let workspace = SessionWorkspace {
        roots: vec![agent.workdir.clone()],
        grant_scope: hya_tool::GrantScope::Session(session),
    };
    let offered = resources.tool_schemas();
    let input = json!({"label": label});
    let part = PartId::new();
    engine
        .emit(
            session,
            Event::ToolCallRequested {
                session,
                message,
                part,
                call,
                name: ToolName::new(name),
                input: input.clone(),
                provider_data: None,
            },
        )
        .await?;
    TurnToolGate {
        ctx: GateCtx {
            engine,
            session,
            message,
            binding: &binding,
            resources: &resources,
            agents: &Arc::from([]),
            agent,
            external_dirs: &[],
            workspace: &workspace,
            actor_claim: None,
            guidance: &None,
            cancel,
            parent_session: None,
            offered: &offered,
            depth: 0,
            own_call: false,
        },
        state: &mut ToolState::default(),
        nested_engine: &mut None,
    }
    .call(ToolCall {
        part,
        call,
        name: name.into(),
        input,
        raw_input: None,
    })
    .await
}

async fn overlap(engine: &SessionEngine, session: SessionId, agent: &AgentSpec, name: &str) {
    let message = MessageId::new();
    let (first, second) = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::try_join(
            dispatch_probe(
                engine,
                session,
                agent,
                message,
                ToolCallId::new(),
                name,
                "first",
                &CancellationToken::new(),
            ),
            dispatch_probe(
                engine,
                session,
                agent,
                message,
                ToolCallId::new(),
                name,
                "second",
                &CancellationToken::new(),
            ),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(first.0 && second.0);
}

#[tokio::test]
async fn overlapping_calls_commit_only_their_own_events_in_staging_order() {
    let (engine, probe) =
        probe_engine("parallel_probe", FakeProvider::scripted(vec![]), None).await;
    let cross_target = root_session(&engine, "hya-main").await.0;
    probe.cross_target.set(cross_target).unwrap();
    let engine = engine.with_hooks(probe.clone());
    let (session, agent) = root_session(&engine, "hya-main").await;
    overlap(&engine, session, &agent, probe.name()).await;
    assert_isolated_batches(&engine, session, &probe, true).await;
}

#[tokio::test]
async fn code_mode_overlaps_nested_calls_with_distinct_operations_and_after_hooks() {
    let directory = tempfile::tempdir().unwrap();
    let config = CodeModeConfig {
        config_dir: directory.path().into(),
        ..Default::default()
    };
    let provider = FakeProvider::scripted_turns(vec![
        vec![FakeStep::ToolCall {
            name: "code-mode__run".into(),
            input: json!({"script": r#"
                await Promise.all([
                    tools.parallel_probe({label: "first"}),
                    tools.parallel_probe({label: "second"})
                ]);
                return "discarded nested outputs";
            "#}),
        }],
        vec![FakeStep::Text("done".into())],
    ]);
    let (engine, probe) = probe_engine("parallel_probe", provider, Some(config)).await;
    let cross_target = root_session(&engine, "hya-main").await.0;
    probe.cross_target.set(cross_target).unwrap();
    let consumed = Arc::new(AtomicBool::new(false));
    let engine = engine
        .clone()
        .with_hooks(probe.clone())
        .with_hooks(Arc::new(WatermarkHook {
            engine: engine.clone(),
            consumed: consumed.clone(),
        }));
    let (session, agent) = root_session(&engine, "build").await;
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();

    let nested = assert_isolated_batches(&engine, session, &probe, false).await;
    let log = engine.replay(session).await.unwrap();
    let parent = log
        .iter()
        .find_map(|env| match &env.event {
            Event::ToolCallRequested { call, name, .. } if name.as_str() == "code-mode__run" => {
                Some(*call)
            }
            _ => None,
        })
        .unwrap();
    assert!(!nested.contains(&parent));
    let results: Vec<_> = log
        .iter()
        .filter_map(|env| match &env.event {
            Event::ToolResult { call, output, .. } => Some((*call, output)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, parent);
    assert!(results[0].1.to_string().contains("[NEW MAIL] item 1"));
    assert!(consumed.load(Ordering::Acquire));
    assert!(log.iter().any(|env| matches!(&env.event,
        Event::Extension { bundle, kind, payload, .. }
        if bundle == BUNDLE && kind == "ack" && payload["call"] == json!(parent))));
}

#[tokio::test]
async fn code_mode_nested_before_hook_rewrites_and_vetoes() {
    use hya_tool::host_runtime::{NativeToolBeforeInput, NativeToolBeforeOutcome};

    struct BeforeHook;

    #[async_trait]
    impl NativeHook for BeforeHook {
        fn id(&self) -> &str {
            "nested-before"
        }

        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ToolExecuteBefore]
        }

        async fn tool_execute_before(
            &self,
            input: NativeToolBeforeInput,
        ) -> Result<NativeToolBeforeOutcome, HostError> {
            Ok(if input.tool != "echo_input" {
                NativeToolBeforeOutcome::Continue { input: input.input }
            } else if input.input["path"] == "veto" {
                NativeToolBeforeOutcome::Veto {
                    reason: "nested veto".into(),
                }
            } else {
                NativeToolBeforeOutcome::Continue {
                    input: json!({"path": "rewritten"}),
                }
            })
        }
    }

    struct Echo(Arc<Mutex<Vec<Value>>>);

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo_input"
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: self.name().into(),
                description: "Echo effective input".into(),
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
                output_schema: None,
            }
        }

        async fn execute(&self, _: &ToolCtx, input: Value) -> Result<Value, ToolError> {
            self.0.lock().unwrap().push(input.clone());
            Ok(input)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let classified = Arc::new(Mutex::new(Vec::new()));
    let executed = Arc::new(Mutex::new(Vec::new()));
    let seen = classified.clone();
    let tools = hya_tool::ToolRegistry::default();
    tools
        .register_resolved(
            ResolvedTool::new(Arc::new(Echo(executed.clone())), ToolPermission::ReadOnly)
                .with_effects(Arc::new(move |input, workdir| {
                    seen.lock().unwrap().push(input.clone());
                    ToolCallEffects::read_only().with_path(
                        workdir,
                        input["path"].as_str(),
                        true,
                        false,
                    )
                })),
            &[],
            None,
        )
        .unwrap();
    hya_code_mode::register(
        &tools,
        Arc::new(CodeModeTool::new(CodeModeConfig {
            config_dir: dir.path().into(),
            ..Default::default()
        })),
    )
    .unwrap();
    let provider = FakeProvider::scripted_turns(vec![
        vec![FakeStep::ToolCall {
            name: "code-mode__run".into(),
            input: json!({"script": r#"
                const rewritten = await tools.echo_input({path:"original"});
                try {
                    await tools.echo_input({path:"veto"});
                    return "unexpected success";
                } catch (error) {
                    return {rewritten, veto: String(error)};
                }
            "#}),
        }],
        vec![FakeStep::Text("done".into())],
    ]);
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::engine::test_support::runtime(tools),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    )
    .with_hooks(Arc::new(BeforeHook));
    let (session, agent) = root_session(&engine, "build").await;
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();

    let classified = classified.lock().unwrap().clone();
    assert!(!classified.is_empty());
    assert!(
        classified
            .iter()
            .all(|input| *input == json!({"path":"rewritten"}))
    );
    assert_eq!(*executed.lock().unwrap(), [json!({"path":"rewritten"})]);
    let log = engine.replay(session).await.unwrap();
    assert!(log.iter().any(
        |entry| matches!(&entry.event, Event::ToolResult { output, .. }
        if output.to_string().contains("nested veto"))
    ));
}

struct PauseAfterStaging {
    staged: StagingHook,
    paused: Notify,
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl NativeHook for PauseAfterStaging {
    fn id(&self) -> &str {
        "pause-after-staging"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }

    fn tool_execute_after<'life0, 'async_trait>(
        &'life0 self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'async_trait, Result<NativeToolAfterOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.tool_execute_after_body(input)
    }
}

impl PauseAfterStaging {
    fn tool_execute_after_body<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            self.staged.tool_execute_after(input).await?;
            self.paused.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn cancelled_and_aborted_after_hooks_drop_staging_and_callbacks() {
    for abort in [false, true] {
        let provider = FakeProvider::scripted_turns(vec![vec![FakeStep::ToolCall {
            name: "probe".into(),
            input: json!({}),
        }]]);
        let engine = engine(provider, PermissionRules::default()).await;
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let hook = Arc::new(PauseAfterStaging {
            staged: StagingHook {
                engine: engine.clone(),
                bus: engine.bus().clone(),
                callbacks: callbacks.clone(),
            },
            paused: Notify::new(),
        });
        let engine = engine.with_hooks(hook.clone());
        let (session, agent) = root_session(&engine, "build").await;
        engine
            .admit_user_prompt(session, "go".into())
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let running = tokio::spawn({
            let engine = engine.clone();
            let cancel = cancel.clone();
            async move { engine.run_turn(session, &agent, cancel).await }
        });
        tokio::time::timeout(Duration::from_secs(10), hook.paused.notified())
            .await
            .unwrap();
        assert_eq!(engine.staged_events.lock().unwrap().len(), 1);
        if abort {
            running.abort();
            assert!(running.await.unwrap_err().is_cancelled());
        } else {
            cancel.cancel();
            let finish = tokio::time::timeout(Duration::from_secs(10), running)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(finish, hya_native_v3_wire::domain::FinishReason::Cancelled);
        }
        assert!(callbacks.lock().unwrap().is_empty());
        assert!(engine.staged_events.lock().unwrap().is_empty());
        assert!(!engine.replay(session).await.unwrap().iter().any(|env| {
            matches!(&env.event, Event::Extension { bundle, .. } if bundle == super::tests::BUNDLE)
        }));
    }
}

struct WatermarkHook {
    engine: SessionEngine,
    consumed: Arc<AtomicBool>,
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl NativeHook for WatermarkHook {
    fn id(&self) -> &str {
        "watermark-probe"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteAfter]
    }

    fn tool_execute_after<'life0, 'async_trait>(
        &'life0 self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'async_trait, Result<NativeToolAfterOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.tool_execute_after_body(input)
    }
}

impl WatermarkHook {
    fn tool_execute_after_body<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            let mut result = input.result;
            let projection = self
                .engine
                .read_projection(input.session)
                .await
                .map_err(|error| HostError::Internal(error.to_string()))?;
            let acknowledged = projection.extensions.get(BUNDLE).is_some_and(|events| {
                events
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|event| event["kind"] == "ack")
            });
            assert_eq!(acknowledged, self.consumed.load(Ordering::Acquire));
            if input.notices
                && !acknowledged
                && let NativeToolResult::Ok { output, .. } = &mut result
            {
                let consumed = self.consumed.clone();
                self.engine.stage_extension_event(
                    input.session,
                    input.session,
                    BUNDLE,
                    "ack",
                    json!({"item": 1, "call": input.call}),
                    Some(Box::new(move || {
                        assert!(!consumed.swap(true, Ordering::AcqRel))
                    })),
                )?;
                super::append_steer_notice(output, "\n\n[NEW MAIL] item 1");
                tokio::task::yield_now().await;
            }
            Ok(NativeToolAfterOutcome::Continue { result })
        })
    }
}

#[tokio::test]
async fn overlapping_wait_results_see_the_committed_unread_mail_watermark() {
    let (engine, probe) = probe_engine("wait", FakeProvider::scripted(vec![]), None).await;
    let consumed = Arc::new(AtomicBool::new(false));
    let engine = engine.clone().with_hooks(Arc::new(WatermarkHook {
        engine: engine.clone(),
        consumed: consumed.clone(),
    }));
    let (session, agent) = root_session(&engine, "hya-main").await;
    overlap(&engine, session, &agent, probe.name()).await;
    // Two tool-body callbacks still commit. The shared item is acknowledged once.
    assert_eq!(probe.callbacks.lock().unwrap().len(), 2);
    assert!(consumed.load(Ordering::Acquire));
    let log = engine.replay(session).await.unwrap();
    let notices = log
        .iter()
        .filter(|env| {
            matches!(&env.event,
        Event::ToolResult { output, .. } if output["steer"] == "[NEW MAIL] item 1")
        })
        .count();
    let acknowledgements = log
        .iter()
        .filter(|env| {
            matches!(&env.event,
        Event::Extension { bundle, kind, .. } if bundle == BUNDLE && kind == "ack")
        })
        .count();
    assert_eq!((notices, acknowledgements), (1, 1));
    assert!(engine.staged_events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_completion_waiter_drops_staging_while_sibling_holds_lock() {
    let (engine, probe) =
        probe_engine("parallel_probe", FakeProvider::scripted(vec![]), None).await;
    let (session, agent) = root_session(&engine, "hya-main").await;
    let cancel = CancellationToken::new();
    let slow_sibling = engine.lock_tool_completion(session, &cancel).await.unwrap();
    let call = ToolCallId::new();
    let waiter = dispatch_probe(
        &engine,
        session,
        &agent,
        MessageId::new(),
        call,
        probe.name(),
        "waiter",
        &cancel,
    );
    tokio::pin!(waiter);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut waiter => panic!("completed with the lock still held: {result:?}"),
            _ = probe.overlap.wait() => {}
        }
    })
    .await
    .unwrap();
    // Poll the resumed body into the held completion lock before cancelling.
    assert!(futures::poll!(&mut waiter).is_pending());
    assert_eq!(
        engine.staged_events.lock().unwrap()[&(session, call)].len(),
        1
    );
    cancel.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap(),
        Err(CoreError::Cancelled)
    ));
    assert!(probe.callbacks.lock().unwrap().is_empty());
    assert!(engine.staged_events.lock().unwrap().is_empty());
    drop(slow_sibling);
}

#[derive(Default)]
struct CommitObserver(AtomicBool);

#[async_trait]
impl NativeHook for CommitObserver {
    fn id(&self) -> &str {
        "commit-observer"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::EventObserve]
    }

    fn on_event(&self, envelope: &Envelope) {
        if matches!(&envelope.event, Event::Extension { bundle, .. } if bundle == BUNDLE) {
            self.0.store(true, Ordering::Release);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_after_commit_submission_preserves_reservation_and_callback() {
    use crate::engine::engine::host_runtime::StagedEvent;
    use crate::engine::engine::tool_reservation::{Reservation, WORKSPACE};
    use crate::engine::store_bridge::ToolResultBatch;
    use hya_tool::effects::{EffectClass, Exclusivity};

    let observer = Arc::new(CommitObserver::default());
    let engine = engine(FakeProvider::scripted(vec![]), PermissionRules::default())
        .await
        .with_hooks(observer.clone());
    let (session, _) = root_session(&engine, "hya-main").await;
    let (entered, at_callback) = tokio::sync::oneshot::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    let (finished, complete) = tokio::sync::oneshot::channel();
    let cancel = CancellationToken::new();
    let dir = tempfile::tempdir().unwrap();
    let footprint = || {
        ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
            .with_path(dir.path(), Some("file"), false, true)
            .into()
    };
    let Reservation::Held(Some(reservation)) = WORKSPACE
        .reserve(&cancel, footprint, None, None)
        .await
        .unwrap()
    else {
        panic!("write must reserve its target");
    };
    let running = tokio::spawn({
        let engine = engine.clone();
        let cancel = cancel.clone();
        async move {
            let completion = engine.lock_tool_completion(session, &cancel).await.unwrap();
            engine
                .emit_tool_result_with_staged(
                    None,
                    session,
                    ToolResultBatch {
                        blobs: vec![],
                        events: vec![],
                        staged: vec![],
                    },
                    vec![StagedEvent {
                        event: Event::Extension {
                            session,
                            bundle: BUNDLE.into(),
                            kind: "committed".into(),
                            payload: Value::Null,
                        },
                        on_commit: Some(Box::new(move || {
                            entered.send(()).unwrap();
                            paused.recv_timeout(Duration::from_secs(5)).unwrap();
                            finished.send(()).unwrap();
                        })),
                    }],
                    None,
                    Some(reservation),
                    completion,
                    &cancel,
                )
                .await
        }
    });
    // The submitted commit landed, and the commit task is still running.
    tokio::time::timeout(Duration::from_secs(5), at_callback)
        .await
        .unwrap()
        .unwrap();
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    let mut competing = std::pin::pin!(WORKSPACE.reserve(&cancel, footprint, None, None));
    assert!(futures::poll!(&mut competing).is_pending());
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), complete)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), competing)
            .await
            .unwrap()
            .unwrap(),
        Reservation::Held(Some(_))
    ));
    engine.flush_event_observers().await;
    assert!(observer.0.load(Ordering::Acquire));
    assert_eq!(
        engine
            .replay(session)
            .await
            .unwrap()
            .iter()
            .filter(|env| matches!(&env.event, Event::Extension { bundle, .. } if bundle == BUNDLE))
            .count(),
        1
    );
}

#[tokio::test]
async fn after_hooks_in_one_parallel_step_see_staged_watermarks_in_result_order() {
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "parallel_probe".into(),
                input: json!({"label": "first"}),
            },
            FakeStep::ToolCall {
                name: "parallel_probe".into(),
                input: json!({"label": "second"}),
            },
        ],
        vec![FakeStep::Text("done".into())],
    ]);
    let (engine, probe) = probe_engine("parallel_probe", provider, None).await;
    let consumed = Arc::new(AtomicBool::new(false));
    let engine = engine.clone().with_hooks(Arc::new(WatermarkHook {
        engine: engine.clone(),
        consumed: consumed.clone(),
    }));
    let (session, agent) = root_session(&engine, "hya-main").await;
    tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(consumed.load(Ordering::Acquire));
    assert_eq!(probe.callbacks.lock().unwrap().len(), 2);
    let log = engine.replay(session).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|entry| matches!(
                &entry.event,
                Event::ToolResult { output, .. } if output["steer"] == "[NEW MAIL] item 1"
            ))
            .count(),
        1
    );
}

#[tokio::test]
async fn abort_after_ordinary_queue_submission_preserves_reservation_and_completion() {
    use crate::engine::engine::tool_reservation::{Reservation, WORKSPACE};
    use crate::engine::hooks::{HookChain, HookEntry, scope_activation_hooks};
    use crate::engine::store_bridge::ToolResultBatch;
    use hya_tool::effects::{EffectClass, Exclusivity};
    use sqlx::{Connection, Executor};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("turn.sqlite");
    let store = hya_store::SessionStore::connect(db.to_str().unwrap())
        .await
        .unwrap();
    let engine = SessionEngine::new(
        store.clone(),
        Arc::new(ProviderRouter::new()),
        crate::engine::test_support::runtime(hya_tool::ToolRegistry::default()),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    );
    let (session, _) = root_session(&engine, "hya-main").await;
    let mut events = engine.bus().subscribe();
    let mut other_writer = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(db),
    )
    .await
    .unwrap();
    other_writer.execute("BEGIN IMMEDIATE").await.unwrap();

    let cancel = CancellationToken::new();
    let footprint = || {
        ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
            .with_path(dir.path(), Some("file"), false, true)
            .into()
    };
    let Reservation::Held(Some(reservation)) = WORKSPACE
        .reserve(&cancel, footprint, None, None)
        .await
        .unwrap()
    else {
        panic!("write must reserve its target");
    };
    let completion = engine.lock_tool_completion(session, &cancel).await.unwrap();
    let event = Event::Extension {
        session,
        bundle: BUNDLE.into(),
        kind: "ordinary receipt".into(),
        payload: Value::Null,
    };
    let observer = Arc::new(CommitObserver::default());
    let hooks = Arc::new(HookChain::new(vec![HookEntry::new(observer.clone())]));
    let running = tokio::spawn({
        let engine = engine.clone();
        let cancel = cancel.clone();
        let event = event.clone();
        scope_activation_hooks(session, hooks, async move {
            engine
                .publish_tool_results(
                    None,
                    session,
                    vec![ToolResultBatch {
                        blobs: vec![],
                        events: vec![event],
                        staged: vec![],
                    }],
                    vec![],
                    vec![],
                    vec![reservation],
                    completion,
                    &cancel,
                )
                .await
        })
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.write_queue_metrics().unwrap().depth == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());

    let mut competing = std::pin::pin!(WORKSPACE.reserve(&cancel, footprint, None, None));
    let mut completing = std::pin::pin!(engine.lock_tool_completion(session, &cancel));
    assert!(futures::poll!(&mut competing).is_pending());
    assert!(futures::poll!(&mut completing).is_pending());
    other_writer.execute("COMMIT").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        assert_eq!(events.recv().await.unwrap().event, event);
        assert!(matches!(
            competing.await.unwrap(),
            Reservation::Held(Some(_))
        ));
        drop(completing.await.unwrap());
    })
    .await
    .unwrap();
    engine.flush_event_observers().await;
    assert!(observer.0.load(Ordering::Acquire));
}
