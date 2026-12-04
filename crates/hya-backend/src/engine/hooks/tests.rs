use std::sync::Arc;

use async_trait::async_trait;
use hya_native_v3_wire::domain::{MessageId, ModelRef, SessionId};
use hya_tool::host_runtime::HostError;
use serde_json::{Value, json};

use super::*;

#[tokio::test]
async fn replaceable_activation_hooks_support_none_some_none() {
    let session = SessionId::new();
    scope_optional_activation_hooks(session, None, async {
        assert!(activation_hook_for(session).is_none());
        replace_activation_hooks(session, Some(Arc::new(HookChain::default())));
        assert!(activation_hook_for(session).is_some());
        replace_activation_hooks(session, None);
        assert!(activation_hook_for(session).is_none());
    })
    .await;
}

/// Prefixes rewritten text, retries with its own model name, and answers
/// `test/bundle:point` with its name.
struct PrefixHook {
    name: &'static str,
    declared: Vec<String>,
}

impl PrefixHook {
    fn named(name: &'static str) -> Arc<dyn NativeHook> {
        Arc::new(Self {
            name,
            declared: vec!["test/bundle:point".to_string()],
        })
    }
}

#[async_trait]
impl NativeHook for PrefixHook {
    fn id(&self) -> &str {
        self.name
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::MessageUserBefore, HookPoint::ModelFallback]
    }

    fn declared_points(&self) -> &[String] {
        &self.declared
    }

    async fn message_user_before(
        &self,
        input: NativeMessageUserBeforeInput,
    ) -> Result<String, HostError> {
        Ok(format!("{}{}", self.name, input.text))
    }

    async fn model_fallback(
        &self,
        _input: NativeModelFallbackInput,
    ) -> Result<Option<ModelRef>, HostError> {
        Ok(Some(ModelRef::new(self.name)))
    }

    async fn invoke_declared(
        &self,
        _point: &str,
        _input: Value,
    ) -> Result<Option<Value>, HostError> {
        Ok(Some(json!(self.name)))
    }
}

/// Implements every point and declares nothing, answering with defaults.
struct DeferHook;

#[async_trait]
impl NativeHook for DeferHook {
    fn id(&self) -> &str {
        "defer"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &HookPoint::ALL
    }
}

/// Fails every call.
struct FailingHook;

#[async_trait]
impl NativeHook for FailingHook {
    fn id(&self) -> &str {
        "failing"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::MessageUserBefore]
    }

    async fn message_user_before(
        &self,
        _input: NativeMessageUserBeforeInput,
    ) -> Result<String, HostError> {
        Err(HostError::Internal("boom".into()))
    }
}

fn fallback_input() -> NativeModelFallbackInput {
    NativeModelFallbackInput {
        session: SessionId::new(),
        root_session: SessionId::new(),
        agent: None,
        message: MessageId::new(),
        model: ModelRef::new("alpha"),
        error_class: ModelFailureClass::Retryable.as_str().to_string(),
        error_message: "reset".to_string(),
        attempt: 1,
        tried: vec![ModelRef::new("alpha")],
    }
}

/// `model.fallback`: give-ups pass the consult on, and the first named
/// model in dispatch order wins.
#[tokio::test]
async fn model_fallback_first_retry_wins() {
    let chain = HookChain::of_hooks([
        Arc::new(DeferHook) as Arc<dyn NativeHook>,
        PrefixHook::named("beta"),
        PrefixHook::named("gamma"),
    ]);
    assert_eq!(
        chain.model_fallback(fallback_input()).await,
        Some(ModelRef::new("beta"))
    );
    assert_eq!(
        HookChain::of_hooks([Arc::new(DeferHook) as Arc<dyn NativeHook>])
            .model_fallback(fallback_input())
            .await,
        None
    );
}

/// Rewrites feed each output into the next entry; a failing entry is
/// skipped, and an entry scoped away from the point is not called.
#[tokio::test]
async fn rewrites_run_in_registration_order_skipping_failures_and_scoped_entries() {
    let chain = HookChain::new(vec![
        HookEntry::new(PrefixHook::named("a")),
        HookEntry::new(Arc::new(FailingHook)),
        HookEntry::scoped(
            PrefixHook::named("x"),
            &["acme/hook/chat.params".to_string()],
        ),
        HookEntry::new(PrefixHook::named("b")),
    ]);
    let text = chain
        .message_user_before(NativeMessageUserBeforeInput {
            session: SessionId::new(),
            text: "body".to_string(),
        })
        .await;
    assert_eq!(text, "babody");
}

/// A hook implementing every point with defaults leaves every payload as is.
#[tokio::test]
async fn default_hook_methods_are_noops() {
    let session = SessionId::new();
    let chain = HookChain::of_hooks([Arc::new(DeferHook) as Arc<dyn NativeHook>]);
    assert_eq!(
        chain
            .compaction_before(NativeCompactionBeforeInput {
                session,
                trigger: NativeCompactionTrigger::Overflow,
                messages_token_estimate: 10,
            })
            .await,
        NativeCompactionDecision::Proceed
    );
    chain
        .compaction_after(NativeCompactionAfterInput {
            session,
            summary_tokens: 1,
        })
        .await;
    chain.session_start(session).await;
    chain.session_end(session).await;
    assert!(!chain.declares("test/bundle:point"));
    assert_eq!(
        chain
            .invoke_declared("test/bundle:point", Value::Null)
            .await,
        None
    );
}

/// Bundle-declared points are answered by the latest implementer, and only
/// entries that admit the point are asked.
#[tokio::test]
async fn declared_points_answer_from_the_latest_admitting_entry() {
    let chain = HookChain::new(vec![
        HookEntry::new(PrefixHook::named("early")),
        HookEntry::new(PrefixHook::named("late")),
        HookEntry::scoped(
            PrefixHook::named("hidden"),
            &["acme/hook/event".to_string()],
        ),
    ]);
    assert!(chain.declares("test/bundle:point"));
    assert!(!chain.declares("other/bundle:point"));
    assert_eq!(
        chain
            .invoke_declared("test/bundle:point", Value::Null)
            .await,
        Some(json!("late"))
    );
}

/// Records lifecycle calls under its name; refuses `session.close.before`,
/// fails `runtime.restored` and holds work on `turn.stop` when `refuse` is
/// set.
struct LifecycleHook {
    name: &'static str,
    refuse: bool,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

impl LifecycleHook {
    fn record(&self, point: &str) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("{}:{point}", self.name));
    }
}

#[async_trait]
impl NativeHook for LifecycleHook {
    fn id(&self) -> &str {
        self.name
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[
            HookPoint::ModelStreamPermit,
            HookPoint::TurnStop,
            HookPoint::SessionClose,
            HookPoint::HeadlessRun,
            HookPoint::SessionRestore,
            HookPoint::RuntimeRestored,
        ]
    }

    async fn model_stream_permit(
        &self,
        input: NativeStreamPermitInput,
    ) -> Result<Option<NativeStreamPermit>, HostError> {
        self.record("permit");
        let calls = Arc::clone(&self.calls);
        let name = self.name;
        Ok(Some(NativeStreamPermit(Box::new(DropRecorder {
            calls,
            line: format!("{name}:released:{}", input.depth),
        }))))
    }

    async fn turn_stop(&self, _input: NativeTurnStopInput) -> Result<bool, HostError> {
        self.record("stop");
        Ok(self.refuse)
    }

    async fn session_close(&self, _input: NativeSessionCloseInput) -> Result<(), HostError> {
        self.record("close");
        if self.refuse {
            return Err(HostError::InvalidInput(format!("{} refuses", self.name)));
        }
        Ok(())
    }

    async fn headless_run(
        &self,
        input: NativeHeadlessRunInput,
    ) -> Result<Option<String>, HostError> {
        Ok((input.phase == HeadlessRunPhase::End).then(|| format!("{} pending", self.name)))
    }

    async fn session_restore(
        &self,
        _input: NativeSessionRestoreInput,
    ) -> Result<Option<String>, HostError> {
        Ok(Some(format!("{} restored", self.name)))
    }

    async fn runtime_restored(&self) -> Result<(), HostError> {
        self.record("restored");
        if self.refuse {
            return Err(HostError::Unavailable(format!(
                "{} cannot restore",
                self.name
            )));
        }
        Ok(())
    }
}

struct DropRecorder {
    calls: Arc<std::sync::Mutex<Vec<String>>>,
    line: String,
}

impl Drop for DropRecorder {
    fn drop(&mut self) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(std::mem::take(&mut self.line));
    }
}

#[tokio::test]
async fn lifecycle_points_fan_out_and_close_refusals_run_latest_first() {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook = |name, refuse| -> Arc<dyn NativeHook> {
        Arc::new(LifecycleHook {
            name,
            refuse,
            calls: Arc::clone(&calls),
        })
    };
    let chain = HookChain::of_hooks([hook("first", true), hook("second", false)]);
    let session = SessionId::new();
    let taken = || std::mem::take(&mut *calls.lock().unwrap_or_else(|e| e.into_inner()));

    let permits = chain
        .model_stream_permit(NativeStreamPermitInput {
            session,
            root: session,
            depth: 1,
        })
        .await
        .unwrap();
    assert_eq!(permits.len(), 2);
    drop(permits);
    assert_eq!(
        taken(),
        [
            "first:permit",
            "second:permit",
            "first:released:1",
            "second:released:1"
        ]
    );

    let refused = chain
        .session_close(NativeSessionCloseInput { session })
        .await;
    assert_eq!(
        refused,
        Err(HostError::InvalidInput("first refuses".into()))
    );
    assert_eq!(taken(), ["second:close", "first:close"]);

    // One observer holding back its own work makes the stop take effect.
    assert!(
        chain
            .turn_stop(NativeTurnStopInput {
                session,
                cause: hya_native_v3_wire::domain::FinishCause::UserCancel,
            })
            .await
    );
    // Every observer runs; the failure is returned so startup fails.
    assert_eq!(
        chain.runtime_restored().await,
        Err(HostError::Unavailable("first cannot restore".into()))
    );
    assert_eq!(
        taken(),
        [
            "first:stop",
            "second:stop",
            "first:restored",
            "second:restored"
        ]
    );

    let input = |phase| NativeHeadlessRunInput { session, phase };
    assert!(
        chain
            .headless_run(input(HeadlessRunPhase::Start))
            .await
            .is_empty()
    );
    assert_eq!(
        chain.headless_run(input(HeadlessRunPhase::End)).await,
        ["first pending", "second pending"]
    );
    assert_eq!(
        chain.session_restore(session).await,
        ["first restored", "second restored"]
    );
}

struct BeforeProbe {
    seen: tokio::sync::mpsc::UnboundedSender<Arc<NativeToolBeforeInput>>,
    release: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl HostHook for BeforeProbe {
    fn id(&self) -> &str {
        "before-probe"
    }

    async fn before(
        &self,
        input: Arc<NativeToolBeforeInput>,
    ) -> Result<BeforeHookOutcome, HostError> {
        self.seen.send(input).unwrap();
        if let Some(release) = &self.release {
            release.notified().await;
            return Ok(BeforeHookOutcome::Veto("observer veto".into()));
        }
        Ok(BeforeHookOutcome::Continue)
    }
}

fn read_input() -> NativeToolBeforeInput {
    NativeToolBeforeInput {
        session: SessionId::new(),
        message: MessageId::new(),
        call: hya_native_v3_wire::domain::ToolCallId::new(),
        tool: "read".into(),
        input: json!({"path": "note.txt"}),
    }
}

#[tokio::test]
async fn matching_observer_shares_payload_and_cannot_block_or_veto() {
    let (seen, mut recorded) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let hook = |pattern, mode, release| {
        HostToolHook::new(
            HookPoint::ToolExecuteBefore,
            HookMatcher::parse(pattern, false).unwrap(),
            mode,
            Arc::new(BeforeProbe {
                seen: seen.clone(),
                release,
            }),
        )
    };
    let chain = HookChain::new(vec![HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(
        Arc::from([
            hook("write|edit", HookMode::Intercept, None),
            hook("*", HookMode::Observe, Some(release.clone())),
            hook("read", HookMode::Intercept, None),
        ]),
    )]);
    let input = read_input();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        chain.tool_execute_before(input.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        NativeToolBeforeOutcome::Continue { input: input.input }
    );
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), recorded.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(std::time::Duration::from_secs(2), recorded.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(recorded.try_recv().is_err());
    release.notify_one();
}

#[test]
fn tool_matcher_combines_globs_effects_and_notice_predicates() {
    use hya_tool::effects::EffectClass;
    let matcher = HookMatcher::parse(
        "write|ext__* && effect == workspace_write && notices == true",
        true,
    )
    .unwrap();
    assert!(matcher.matches_tool("ext__update", Some(EffectClass::WorkspaceWrite)));
    assert!(!matcher.matches_tool("write", Some(EffectClass::ReadOnly)));
    assert!(!matcher.matches_tool("read", Some(EffectClass::WorkspaceWrite)));
    assert!(matcher.matches_notices(true));
    assert!(!matcher.matches_notices(false));
    assert!(HookMatcher::parse("notices == true", false).is_err());
    assert!(
        HookMatcher::parse("* && notices == true", true)
            .unwrap()
            .matches_tool("any", None)
    );
}

#[derive(Default)]
struct CountingObserver(std::sync::atomic::AtomicUsize);

#[async_trait]
impl HostHook for CountingObserver {
    fn id(&self) -> &str {
        "counting-observer"
    }

    async fn before(
        &self,
        input: Arc<NativeToolBeforeInput>,
    ) -> Result<BeforeHookOutcome, HostError> {
        std::hint::black_box(input);
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(BeforeHookOutcome::Continue)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "release-only dispatch measurement"]
async fn measure_nonmatching_and_observe_dispatch() {
    use std::{hint::black_box, time::Instant};

    let probe = Arc::new(CountingObserver::default());
    let registration = |pattern, mode| {
        HostToolHook::new(
            HookPoint::ToolExecuteBefore,
            HookMatcher::parse(pattern, false).unwrap(),
            mode,
            probe.clone(),
        )
    };
    let chain = HookChain::new(vec![HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(
        Arc::from([
            registration("edit|write", HookMode::Intercept),
            registration("*", HookMode::Observe),
        ]),
    )]);
    let empty = HookChain::default();
    let input = read_input();
    let grants = TurnHookGrants::default();
    async fn run(
        hooks: &HookChain,
        count: usize,
        input: &NativeToolBeforeInput,
        grants: &TurnHookGrants,
        probe: Option<&CountingObserver>,
    ) -> f64 {
        let mut elapsed = std::time::Duration::ZERO;
        let delivered_before = probe.map_or(0, |probe| {
            probe.0.load(std::sync::atomic::Ordering::Relaxed)
        });
        for batch in (0..count).step_by(32) {
            let size = 32.min(count - batch);
            let start = Instant::now();
            for _ in 0..size {
                black_box(
                    hooks
                        .dispatch_tool_before(
                            input.clone(),
                            None,
                            grants,
                            std::path::Path::new("."),
                        )
                        .await,
                );
            }
            elapsed += start.elapsed();
            // Keep every sample below the queue limit, and time only dispatch.
            if let Some(probe) = probe {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while probe.0.load(std::sync::atomic::Ordering::Relaxed)
                        < delivered_before + batch + size
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }
        }
        elapsed.as_secs_f64() * 1e6 / count as f64
    }
    black_box(run(&chain, 4_096, &input, &grants, Some(&probe)).await);
    let baseline = run(&empty, 100_000, &input, &grants, None).await;
    let installed = run(&chain, 100_000, &input, &grants, Some(&probe)).await;
    let delivered = probe.0.load(std::sync::atomic::Ordering::Relaxed);
    println!(
        "before dispatch: empty {baseline:.3} µs/call, non-match + observe {installed:.3} µs/call, delta {:.3} µs, {delivered} observations delivered",
        installed - baseline
    );
    assert_eq!(delivered, 104_096);
    assert!(installed < 5.0);
}

#[tokio::test]
async fn directory_grant_covers_only_matching_paths_in_the_current_turn() {
    struct GrantCounter(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl HostHook for GrantCounter {
        fn id(&self) -> &str {
            "directory-grant"
        }

        async fn before(
            &self,
            _input: Arc<NativeToolBeforeInput>,
        ) -> Result<BeforeHookOutcome, HostError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(BeforeHookOutcome::Grant {
                directory: Some("docs".into()),
            })
        }
    }

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("docs")).unwrap();
    let probe = Arc::new(GrantCounter(0.into()));
    let grant = HostToolHook::new(
        HookPoint::ToolExecuteBefore,
        HookMatcher::parse("read", false).unwrap(),
        HookMode::Intercept,
        probe.clone(),
    )
    .caching_grants();
    let chain = HookChain::new(vec![
        HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(Arc::from([grant])),
    ]);
    let turn = TurnHookGrants::default();
    let next_turn = TurnHookGrants::default();
    for (path, cache, count) in [
        ("docs/first", &turn, 1),
        ("docs/second", &turn, 1),
        ("docs-other/note", &turn, 2),
        ("docs/../outside", &turn, 3),
        ("docs/second", &next_turn, 4),
    ] {
        let input = NativeToolBeforeInput {
            input: json!({"path": path}),
            ..read_input()
        };
        let result = chain
            .dispatch_tool_before(input.clone(), None, cache, root.path())
            .await;
        assert_eq!(
            result,
            NativeToolBeforeOutcome::Continue { input: input.input }
        );
        assert_eq!(probe.0.load(std::sync::atomic::Ordering::Relaxed), count);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn observation_backlog_delivers_all_512_calls_in_order() {
    let (seen, mut received) = tokio::sync::mpsc::unbounded_channel();
    let observer = HostToolHook::new(
        HookPoint::ToolExecuteBefore,
        HookMatcher::default(),
        HookMode::Observe,
        Arc::new(BeforeProbe {
            seen,
            release: None,
        }),
    );
    let chain = HookChain::new(vec![
        HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(Arc::from([observer])),
    ]);
    // These immediately ready dispatches fill the backlog on a single worker.
    for index in 0..512 {
        let input = NativeToolBeforeInput {
            input: json!(index),
            ..read_input()
        };
        chain.tool_execute_before(input).await;
    }
    assert!(received.try_recv().is_err());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for index in 0..512 {
            assert_eq!(received.recv().await.unwrap().input, json!(index));
        }
    })
    .await
    .unwrap();
}
