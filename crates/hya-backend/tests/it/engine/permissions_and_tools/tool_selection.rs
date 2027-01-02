//! Public selector injection through the real turn, hooks, kernel and store.
use super::*;
use hya_backend::engine::{
    HookChain, HookEntry,
    hooks::{
        ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsState,
        NativeToolBeforeInput, NativeToolBeforeOutcome,
    },
};
use hya_backend::tool::host_runtime::HostError;
use hya_engine::modules::{
    ModuleBinding, ModuleError, ToolCodeMode, ToolRef, ToolSelection as Selection,
    ToolSelectionInput as Input, ToolSelector,
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Seen {
    candidates: Vec<String>,
    interactive: bool,
    actions: bool,
    code: ToolCodeMode,
}
type Decide = dyn Fn(&Input<'_>, usize) -> Result<Selection, ModuleError> + Send + Sync;
struct Selector {
    seen: Mutex<Vec<Seen>>,
    grant: Option<ModuleBinding>,
    decide: Box<Decide>,
}
impl Selector {
    fn new(
        f: impl Fn(&Input<'_>, usize) -> Result<Selection, ModuleError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            seen: Mutex::default(),
            grant: None,
            decide: Box::new(f),
        }
    }
    fn keep(names: &'static [&'static str]) -> Arc<Self> {
        Arc::new(Self::new(move |i, _| {
            Ok(Selection::Select(
                i.candidates
                    .iter()
                    .rev()
                    .filter(|c| names.contains(&c.name))
                    .map(|c| c.tool_ref)
                    .collect(),
            ))
        }))
    }
    fn granted(mut self, revoked: CancellationToken) -> Arc<Self> {
        self.grant = Some(ModuleBinding {
            provider: "test/tools".into(),
            timeout: Duration::from_secs(2),
            fallback: true,
            max_output_bytes: 4096,
            revoked,
        });
        Arc::new(self)
    }
}
impl ToolSelector for Selector {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.grant.as_ref()
    }
    fn select<'a>(&'a self, i: &'a Input<'_>) -> BoxFuture<'a, Result<Selection, ModuleError>> {
        Box::pin(async move {
            assert_eq!(i.provider, "fake");
            assert_eq!(i.depth, 0);
            assert_eq!(i.window_tokens, Some(200_000));
            assert!(!i.candidates.is_empty());
            let candidates = i
                .candidates
                .iter()
                .map(|c| {
                    assert!(c.tool_ref.0 > 0 && c.estimated_tokens > 0);
                    assert!(!matches!(c.name, "todo" | "rewrite"));
                    c.name.to_owned()
                })
                .collect();
            let mut seen = self.seen.lock().unwrap();
            seen.push(Seen {
                candidates,
                interactive: i.interactive,
                actions: i.actions,
                code: i.code_mode,
            });
            (self.decide)(i, seen.len())
        })
    }
}

fn names(tools: &[ToolSchema]) -> Vec<&str> {
    tools.iter().map(|t| t.name.as_str()).collect()
}
async fn engine(provider: Arc<FakeProvider>, selector: Arc<Selector>) -> SessionEngine {
    support::engine_with_provider(provider, crate::common::policy(&["Read(**)"], &[]))
        .await
        .with_tool_selector(selector)
}

struct Edit {
    round: AtomicUsize,
    original: Arc<Mutex<Vec<ToolSchema>>>,
    first: bool,
    calls: Mutex<Vec<String>>,
}
impl NativeHook for Edit {
    crate::doubles::hook!("edit", ChatParams, ToolExecuteBefore, ToolVisibility);
    fn tool_visibility<'a>(
        &'a self,
        _: ToolVisibilityInput,
    ) -> BoxFuture<'a, Result<ToolVisibilityOutcome, HostError>> {
        Box::pin(async {
            Ok(ToolVisibilityOutcome::AllowOnly {
                tools: ["read", "glob", "write"].map(str::to_owned).into(),
            })
        })
    }
    fn tool_execute_before<'a>(
        &'a self,
        i: NativeToolBeforeInput,
    ) -> BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(i.tool);
            Ok(NativeToolBeforeOutcome::Continue { input: i.input })
        })
    }
}
impl ChatParamsHook for Edit {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        _: &'a ChatParamsContext,
        s: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let round = self.round.fetch_add(1, Ordering::Relaxed);
            let system = s.request().system.as_deref().unwrap();
            assert!(!system.contains("<tools>") && !system.contains("instead of bash"));
            let tools = &s.request().tools;
            if self.first {
                assert!(names(tools).contains(&"read"));
                assert!(!names(tools).contains(&"write"));
                if round == 0 {
                    *self.original.lock().unwrap() = tools.clone();
                    s.replace_tools(
                        tools
                            .iter()
                            .filter(|t| t.name.as_str() != "read")
                            .cloned()
                            .collect(),
                    );
                }
            } else if round == 0 {
                assert!(!names(tools).contains(&"read"));
                s.replace_tools(self.original.lock().unwrap().clone());
                s.patch_scalars(ChatParamsScalarPatch {
                    system: Some(Some("free text: read write".into())),
                    ..Default::default()
                });
            }
        })
    }
}

#[tokio::test]
async fn final_tools_guard_mixed_calls_restore_next_round_and_replay_actual_digests() {
    let dir = support::TestDir::new("selection");
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::tool("read", json!({"path":"x"})),
            FakeStep::tool("glob", json!({"pattern":"*"})),
            FakeStep::tool("write", json!({"path":"x","content":"bad"})),
            FakeStep::tool("report", json!({})),
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        FakeStep::text_round("done"),
        FakeStep::text_round("again"),
    ]));
    let selector = Selector::keep(&["glob", "read"]);
    let snapshot = Arc::new(Mutex::new(Vec::new()));
    let edits = [true, false].map(|first| {
        Arc::new(Edit {
            round: AtomicUsize::new(0),
            original: snapshot.clone(),
            first,
            calls: Mutex::default(),
        })
    });
    let hooks = edits
        .iter()
        .map(|e| HookEntry::new(e.clone()).with_chat_params_hook(e.clone()))
        .collect();
    let e = engine(provider.clone(), selector.clone())
        .await
        .with_hook_chain(HookChain::new(hooks));
    let session = support::create_root_session(&e, "hya-main", "fake", dir.path()).await;
    let agent = support::agent_spec("hya-main", "fake", dir.path());
    for msg in ["go", "again"] {
        e.admit_ok(session, msg.into()).await;
        e.expect_stop(session, &agent).await;
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    {
        let seen = selector.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let candidates = &seen[0].candidates;
        assert_eq!(candidates.len(), 3, "{candidates:?}");
        let selected: Vec<_> = candidates
            .iter()
            .map(String::as_str)
            .filter(|n| *n != "write")
            .collect();
        assert_eq!(names(&requests[1].tools)[..2], selected);
        let offered = names(&requests[0].tools);
        assert_eq!(offered.len(), 3);
        assert!(
            ["glob", "todo", "rewrite"]
                .iter()
                .all(|n| offered.contains(n))
        );
        let first = requests[0].system.as_deref().unwrap();
        assert!(first.starts_with("free text: read write\n\n<tools>"));
        assert!(!first.contains("- read:") && !first.contains("- write:"));
        assert!(requests[1].system.as_deref().unwrap().contains("- read:"));
        assert!(!dir.path().join("x").exists());
        for edit in edits {
            assert_eq!(*edit.calls.lock().unwrap(), ["glob"]);
            assert_eq!(edit.round.load(Ordering::Relaxed), 3);
        }
    }
    let log = e.replay(session).await.unwrap();
    let mut calls = BTreeMap::new();
    let mut steps = 0;
    let mut blocked = Vec::new();
    for recorded in &log {
        match &recorded.event {
            Event::StepStarted { view: Some(v), .. } => {
                assert_eq!(
                    v.request_sha256,
                    hya_backend::core_kernel::kernel::request::request_sha256(&requests[steps])
                        .unwrap()
                );
                steps += 1;
            }
            Event::ToolCallRequested { call, name, .. } => {
                calls.insert(*call, name.as_str());
            }
            Event::ToolError {
                call,
                value: Some(v),
                ..
            } => {
                assert_eq!(v["error"]["code"], "TOOL_UNAVAILABLE");
                blocked.push(calls.remove(call).unwrap());
            }
            Event::ToolResult { call, .. } => assert_eq!(calls.remove(call), Some("glob")),
            _ => {}
        }
    }
    assert_eq!(blocked, ["read", "write", "report"]);
    assert!(calls.is_empty());
    assert_eq!(steps, 3);
}

#[tokio::test]
async fn direct_filter_does_not_change_the_nested_plane_or_grant_permissions() {
    let dir = support::TestDir::new("nested-selection");
    let p = Arc::new(FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::tool("probe", json!({})),
            FakeStep::tool("nester", json!({"name":"probe","input":{}})),
            FakeStep::tool(
                "nester",
                json!({"name":"write","input":{"path":"x","content":"no"}}),
            ),
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        FakeStep::text_round("done"),
    ]));
    let e = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(p.clone())),
        Arc::new(RuntimeRegistry::new(nested_tools(), nested_catalog())),
        crate::common::policy(&["Tool(nester)", "Tool(probe)"], &["Edit(**)"]),
    )
    .await
    .with_tool_selector(Selector::keep(&["nester"]));
    let session = support::create_root_session(&e, "nesting-agent", "fake", dir.path()).await;
    e.admit_ok(session, "go".into()).await;
    e.expect_stop(
        session,
        &support::agent_spec("nesting-agent", "fake", dir.path()),
    )
    .await;
    let log = e.replay(session).await.unwrap();
    assert!(log.iter().any(|e|matches!(&e.event,Event::ToolError{value:Some(v),..} if v["error"]["code"]=="TOOL_UNAVAILABLE")));
    assert!(log.iter().any(|e|matches!(&e.event,Event::ToolResult{output,..} if output["outcome"]["ok"]["connected"]==false)));
    assert!(log.iter().any(|e|matches!(&e.event,Event::ToolResult{output,..} if output["outcome"]["error"]["kind"]=="permission")));
    assert!(!dir.path().join("x").exists());
}

#[tokio::test]
async fn actions_narrow_before_selection_and_describe_only_available_writers() {
    for keep in [false, true] {
        let dir = support::TestDir::new("action-tools");
        let p = Arc::new(FakeProvider::scripted_turns(vec![
            FakeStep::tool_round("todo", json!({})),
            FakeStep::text_round("done"),
        ]));
        let selector = Selector::keep(if keep { &["write"] } else { &[] });
        let e = engine(p.clone(), selector.clone()).await.for_actions(false);
        let session = support::create_root_session(&e, "hya-main", "fake", dir.path()).await;
        e.admit_ok(session, "go".into()).await;
        e.expect_stop(
            session,
            &support::agent_spec("hya-main", "fake", dir.path()),
        )
        .await;
        let req = &p.requests()[0];
        assert_eq!(req.tools.len(), usize::from(keep));
        assert_eq!(
            req.system
                .as_deref()
                .unwrap()
                .contains("Use write for artifacts."),
            keep
        );
        let log = e.replay(session).await.unwrap();
        assert!(log.iter().any(|e|matches!(&e.event,Event::ToolError{value:Some(v),..} if v["error"]["code"]=="TOOL_UNAVAILABLE")));
        let seen = selector.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].actions && seen[0].candidates.iter().any(|s| s == "write"));
        assert_eq!(seen[0].code, ToolCodeMode::Disabled);
    }
}

struct Patch<F>(F);
impl<F: Fn() -> Value + Sync + Send> NativeHook for Patch<F> {
    crate::doubles::hook!("patch", ChatParams);
    fn chat_params<'a>(
        &'a self,
        _: hya_backend::engine::hooks::NativeChatParamsInput,
    ) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move { Ok((self.0)()) })
    }
}

#[tokio::test]
async fn interaction_change_forces_new_refs_and_a_stale_reply_cannot_fallback() {
    for stale in [false, true] {
        let dir = support::TestDir::new("interactive-tools");
        let p = Arc::new(FakeProvider::scripted_turns(vec![
            FakeStep::tool_round("missing", json!({})),
            FakeStep::text_round("done"),
        ]));
        let previous = Mutex::new(None);
        let selector = Selector::new(move |i, call| {
            let first = i.candidates[0].tool_ref;
            let old = previous.lock().unwrap().replace(first);
            if call > 1 {
                assert_ne!(old, Some(first));
            }
            Ok(Selection::Select(vec![if stale {
                old.unwrap_or(first)
            } else {
                first
            }]))
        })
        .granted(CancellationToken::new());
        let (interaction, questions) = InteractionPlane::new();
        let receiver = Mutex::new(Some(questions));
        let e = engine(p.clone(), selector.clone())
            .await
            .with_interaction(interaction)
            .with_hooks(Arc::new(Patch(move || {
                receiver.lock().unwrap().take();
                json!({})
            })));
        let session = support::create_root_session(&e, "hya-main", "fake", dir.path()).await;
        e.admit_ok(session, "go".into()).await;
        let r = e
            .run_turn(
                session,
                &support::agent_spec("hya-main", "fake", dir.path()),
                CancellationToken::new(),
            )
            .await;
        if stale {
            assert!(
                r.unwrap_err()
                    .to_string()
                    .contains("invalid module decision")
            );
        } else {
            assert_eq!(r.unwrap(), FinishReason::Stop);
        }
        assert_eq!(p.requests().len(), if stale { 1 } else { 2 });
        let seen = selector.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].interactive && !seen[1].interactive);
    }
}

#[tokio::test]
async fn invalid_decisions_revocation_and_incompatible_model_never_open_a_stream() {
    for case in ["zero", "duplicate", "unknown", "revoked", "late", "model"] {
        let dir = support::TestDir::new("invalid-tools");
        let p = Arc::new(FakeProvider::scripted(FakeStep::text_round("unexpected")));
        let revoked = CancellationToken::new();
        let during = revoked.clone();
        let selector = Selector::new(move |i, _| {
            let id = i.candidates[0].tool_ref;
            Ok(match case {
                "zero" => Selection::Select(vec![ToolRef(0)]),
                "unknown" => Selection::Select(vec![ToolRef(id.0.wrapping_add(999))]),
                "duplicate" => Selection::Select(vec![id, id]),
                "late" => {
                    during.cancel();
                    Selection::Preserve
                }
                "model" => {
                    assert_eq!(i.model, "gpt-5.5");
                    assert!(i.candidates.iter().any(|c| c.name == "apply_patch"));
                    Selection::Preserve
                }
                _ => Selection::Preserve,
            })
        })
        .granted(revoked.clone());
        let e = engine(p.clone(), selector.clone())
            .await
            .with_hooks(Arc::new(Patch(move || {
                if case == "revoked" {
                    revoked.cancel();
                }
                if case == "model" {
                    json!({"model":"fake/claude-opus-5-5"})
                } else {
                    json!({})
                }
            })));
        let model = "fake/gpt-5.5";
        let session = support::create_root_session(&e, "hya-main", model, dir.path()).await;
        e.admit_ok(session, "go".into()).await;
        let error = e
            .run_turn(
                session,
                &support::agent_spec("hya-main", model, dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap_err()
            .to_string();
        let expected = match case {
            "model" => "apply_patch",
            "late" => "cancelled",
            "revoked" => "revoked",
            _ => "invalid module decision",
        };
        assert!(error.contains(expected), "{case}: {error}");
        assert!(p.requests().is_empty());
        assert_eq!(selector.seen.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn one_safe_fallback_preserves_one_round_only() {
    let dir = support::TestDir::new("fallback-tools");
    let p = Arc::new(FakeProvider::scripted_turns(vec![
        FakeStep::tool_round("missing", json!({})),
        FakeStep::text_round("done"),
    ]));
    let selector = Selector::new(|_, call| {
        if call == 1 {
            Err(ModuleError::ExecutionFailed)
        } else {
            Ok(Selection::Select(vec![]))
        }
    })
    .granted(CancellationToken::new());
    let e = engine(p.clone(), selector.clone()).await;
    let session = support::create_root_session(&e, "hya-main", "fake", dir.path()).await;
    e.admit_ok(session, "go".into()).await;
    e.expect_stop(
        session,
        &support::agent_spec("hya-main", "fake", dir.path()),
    )
    .await;
    let requests = p.requests();
    assert!(names(&requests[0].tools).contains(&"read"));
    assert!(!names(&requests[1].tools).contains(&"read"));
    assert_eq!(selector.seen.lock().unwrap().len(), 2);
    let log = e.replay(session).await.unwrap();
    assert_eq!(log.iter().filter(|r|matches!(&r.event,Event::Extension{kind,payload,..} if kind=="module_fallback"&&payload["slot"]=="tools")).count(),1);
    assert!(log.iter().any(|r|matches!(&r.event,Event::ToolError{value:Some(v),..} if v["error"]["code"]=="TOOL_UNAVAILABLE")));
}

#[tokio::test]
async fn code_only_exclusive_and_undeniable_entries_survive_selection() {
    use hya_backend::tool::{ResolvedTool, ToolPermission, ToolViewFlags};
    for (exclusive, hidden) in [(true, false), (false, true), (false, false)] {
        let dir = support::TestDir::new("mode-tools");
        let p = Arc::new(FakeProvider::scripted(FakeStep::text_round("done")));
        let selector = Selector::keep(&[]);
        let tools = support::stand_in_registry();
        tools.set_view_flags(
            "read",
            ToolViewFlags {
                inject: None,
                undeniable: true,
            },
        );
        if hidden {
            tools
                .register_resolved(
                    ResolvedTool::new(support::MarkerTool::new("private"), ToolPermission::Tool)
                        .with_code_only(true),
                    &[],
                    None,
                )
                .unwrap();
        }
        let e = support::engine_with_router_and_runtime(
            Arc::new(ProviderRouter::new().with(p.clone())),
            support::test_runtime(Arc::new(tools)),
            PermissionPolicy::default(),
        )
        .await
        .with_code_tool(Some("bash".into()), exclusive)
        .with_tool_selector(selector.clone());
        let session = support::create_root_session(&e, "hya-main", "fake", dir.path()).await;
        e.admit_ok(session, "go".into()).await;
        e.expect_stop(
            session,
            &support::agent_spec("hya-main", "fake", dir.path()),
        )
        .await;
        let req = &p.requests()[0];
        let offered = names(&req.tools);
        assert_eq!(
            offered.contains(&"bash"),
            exclusive || hidden,
            "{offered:?}"
        );
        assert_eq!(offered.contains(&"read"), !exclusive, "{offered:?}");
        assert!(!offered.contains(&"private"));
        let seen = selector.seen.lock().unwrap();
        if exclusive {
            assert!(seen.is_empty());
        } else {
            assert_eq!(seen[0].code, ToolCodeMode::Shared);
            assert!(
                !seen[0]
                    .candidates
                    .iter()
                    .any(|n| matches!(n.as_str(), "read" | "private" | "report"))
            );
        }
    }
}
