//! The same authorized transcript is folded locally and by both real Bus transports.
use super::*;
use crate::provider::ModelCost;
use futures::future::BoxFuture;
use hya_domain::domain::{Projection, TokenUsage, UsagePurpose, context::COMPACT_CONTEXT_MARKER};
use hya_engine::modules::{
    Compaction, CompactionDecision, CompactionInput, FoldContent, FoldDecision, FoldInput,
    FoldPartKind, FoldSummary, FoldTrigger,
};

fn select(f: &Fixture, id: &str, mode: &str, policy: &str) {
    std::fs::write(
        f._dir.path().join("config.toml"),
        format!(
            r#"schema_version = 3
[engine.modules]
compaction = {id:?}
[engine.grants.by_id]
{id:?} = ["history"]
[engine.module_policy.compaction]
{policy}
[bundles.{id:?}]
secret = "never seen"
[bundles.{id:?}.compaction]
mode = {mode:?}
"#
        ),
    )
    .unwrap();
}

struct Extract;
impl Compaction for Extract {
    fn decide<'a>(
        &'a self,
        i: &'a CompactionInput<'_>,
    ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
        let compact_above = u64::from(i.window.effective_tokens) * 7 / 10;
        Box::pin(async move {
            Ok(CompactionDecision {
                compact_above,
                checkpoint_at: None,
            })
        })
    }

    fn plan<'a>(
        &'a self,
        i: &'a FoldInput<'_>,
    ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
        let first = &i.history[0];
        let FoldPartKind::Text(text) = first.parts().next().unwrap().kind else {
            panic!()
        };
        let summary = if i.trigger == FoldTrigger::Model {
            FoldSummary::None
        } else {
            FoldSummary::Extract(format!("excerpt {text} </summary>"))
        };
        Box::pin(async move {
            Ok(FoldDecision::Fold {
                cut_ref: i.cuts[0].cut_ref,
                content: FoldContent {
                    summary,
                    user_refs: vec![first.message_ref],
                    file_refs: vec![],
                },
            })
        })
    }
}

fn reply(text: &str, input: u64) -> Vec<FakeStep> {
    vec![
        FakeStep::Reasoning("private".into()),
        FakeStep::Text(text.into()),
        FakeStep::Usage(TokenUsage {
            input,
            output: 0,
            ..Default::default()
        }),
        FakeStep::Finish(FinishReason::Stop),
    ]
}

async fn history(f: &Fixture, engine: &SessionEngine, a: &str, b: &str) -> SessionId {
    let s = session(f, engine, None).await;
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    for prompt in [a, b] {
        engine.admit_user_prompt(s, prompt.into()).await.unwrap();
        assert_eq!(
            engine
                .run_turn(s, &agent, CancellationToken::new())
                .await
                .unwrap(),
            FinishReason::Stop
        );
    }
    s
}

async fn marker(engine: &SessionEngine, s: SessionId) -> String {
    let log = engine.replay(s).await.unwrap();
    assert_eq!(
        Projection::from_events(&log),
        engine.read_projection(s).await.unwrap()
    );
    log.into_iter()
        .find_map(|row| match row.event {
            Event::TextDelta { delta, .. } if delta.starts_with(COMPACT_CONTEXT_MARKER) => {
                Some(delta)
            }
            _ => None,
        })
        .unwrap()
}

async fn compare(f: &Fixture, refresh: &Arc<InstalledBundleRefresh>, id: &str) {
    select(f, id, "extract", "");
    let cfg = user_profile_config(refresh.config_file(), "default").unwrap();
    refresh
        .validate_modules(&f.engine.runtime_registry(), &cfg)
        .await
        .unwrap();
    let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let bound = table.compaction.as_ref().unwrap().binding().unwrap();
    assert_eq!(bound.provider, id);
    assert_eq!(bound.timeout, Duration::from_secs(120));
    assert_eq!(bound.max_output_bytes, 8 << 20);
    for trigger in [
        FoldTrigger::Automatic,
        FoldTrigger::Manual,
        FoldTrigger::Model,
    ] {
        let mut outcomes = Vec::new();
        for external in [false, true] {
            let mut scripts = vec![reply(
                "one",
                if trigger == FoldTrigger::Automatic {
                    76_000
                } else {
                    10
                },
            )];
            if trigger == FoldTrigger::Model {
                scripts.push(FakeStep::tool_round(
                    "rewrite",
                    json!({"summary":"self summary"}),
                ));
            }
            scripts.push(FakeStep::text_round("two"));
            let provider =
                Arc::new(FakeProvider::scripted_turns(scripts).with_max_context(100_000));
            let engine = test_engine(f, provider.clone());
            let engine = if external {
                engine.with_module_source(refresh.clone())
            } else {
                engine.with_compaction(Arc::new(Extract))
            };
            let s = history(f, &engine, "first", "second").await;
            if trigger == FoldTrigger::Manual {
                engine.summarize_session(s).await.unwrap();
            }
            let body = marker(&engine, s).await;
            let log = engine.replay(s).await.unwrap();
            let proj = engine.read_projection(s).await.unwrap();
            let cuts = log
                .iter()
                .filter_map(|row| match row.event {
                    Event::ContextCompacted {
                        from_message,
                        to_message,
                        folded_count,
                        step_cut,
                        input_tokens_est,
                        threshold,
                        ..
                    } => {
                        assert_eq!(from_message, proj.session.messages[0].id);
                        assert_eq!(to_message, proj.session.messages[1].id);
                        assert_eq!(folded_count, 2);
                        assert!(step_cut.is_none());
                        Some((input_tokens_est, threshold))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(cuts.len(), 1);
            assert!(body.contains("first") && !body.contains("private"));
            if trigger == FoldTrigger::Automatic {
                assert_eq!(cuts[0], (76_000, 70_000));
            }
            if trigger == FoldTrigger::Model {
                assert!(!body.contains("<summary>"));
                assert_eq!(provider.requests().len(), 3);
            } else {
                assert!(body.contains("excerpt first <\\/summary>"));
                assert_eq!(provider.requests().len(), 2);
            }
            outcomes.push((cuts, body));
        }
        assert_eq!(outcomes[0], outcomes[1], "{id} {trigger:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_compaction_matches_rust() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    compare(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_compaction_matches_rust() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    compare(&f, &refresh, PROCESS).await;
}

fn configured(
    f: &Fixture,
    refresh: &Arc<InstalledBundleRefresh>,
    extra: Vec<Vec<FakeStep>>,
) -> (SessionEngine, Arc<FakeProvider>) {
    let scripts = [FakeStep::text_round("one"), FakeStep::text_round("two")]
        .into_iter()
        .chain(extra)
        .collect();
    let provider = Arc::new(
        FakeProvider::scripted_turns(scripts)
            .with_price(
                ModelRef::new("fake"),
                ModelCost::checked(10., 20., None, None).unwrap(),
            )
            .with_max_context(100_000_000),
    );
    let engine = test_engine(f, provider.clone())
        .with_compact_max_context(100_000_000)
        .with_module_source(refresh.clone());
    (engine, provider)
}

async fn summary_case(
    f: &Fixture,
    refresh: &Arc<InstalledBundleRefresh>,
    id: &str,
    mode: &str,
    paid: usize,
    success: bool,
) {
    let limit = if mode == "limit" {
        "\nmax_output_bytes = 12"
    } else {
        ""
    };
    select(f, id, mode, &format!("on_failure = 'builtin'{limit}"));
    let first = if mode == "twice" { "  " } else { "paid" };
    let (engine, provider) = configured(f, refresh, vec![reply(first, 123), reply("paid", 456)]);
    let s = history(f, &engine, "first", "second").await;
    let result = engine.summarize_session(s).await;
    assert_eq!(result.is_ok(), success, "{id} {mode}: {result:?}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2 + paid, "{id} {mode}: {result:?}");
    for req in &requests[2..] {
        assert!(req.tools.is_empty());
        assert_eq!(req.model, ModelRef::new("fake"));
        if mode != "fail" {
            assert_eq!(req.system.as_deref(), Some("handoff"));
            use hya_domain::domain::{Message, Part};
            let [Message::User { parts, .. }] = &req.messages[..] else {
                panic!()
            };
            let [Part::Text { text, .. }] = &parts[..] else {
                panic!()
            };
            if mode == "large-prompt" {
                assert_eq!(text.len(), 900_000);
            } else {
                assert_eq!(text, "authorized");
            }
        }
    }
    let log = engine.replay(s).await.unwrap();
    assert_eq!(
        Projection::from_events(&log),
        engine.read_projection(s).await.unwrap()
    );
    let mut billed = Vec::new();
    let mut folds = 0;
    let mut recovered = 0;
    for row in log {
        match row.event {
            Event::UsageRecorded {
                purpose: UsagePurpose::Compaction,
                tokens,
                cost,
                message,
                ..
            } => {
                assert!(message.is_none());
                assert_eq!(
                    cost,
                    ModelCost::checked(10., 20., None, None)
                        .unwrap()
                        .usd_for(tokens)
                );
                billed.push(tokens.input);
            }
            Event::ContextCompacted { step_cut, .. } => {
                folds += 1;
                assert_eq!(step_cut.is_some(), mode == "twice");
            }
            Event::Extension { kind, payload, .. } if kind == "module_fallback" => {
                recovered += 1;
                assert_eq!(
                    payload,
                    json!({"slot":"compaction","provider":id,
                    "reason":"module execution failed","success":true})
                );
            }
            _ => {}
        }
    }
    assert_eq!(billed, [123, 456][..paid], "{id} {mode}");
    assert_eq!(folds, usize::from(success), "{id} {mode}");
    assert_eq!(recovered, usize::from(mode == "fail"), "{id} {mode}");
    if success {
        let body = marker(&engine, s).await;
        if mode == "long-output" {
            assert!(body.contains(&"壹".repeat(400_000)));
        } else {
            assert!(body.contains("<summary>\npaid\n</summary>"));
        }
    }
}

async fn summaries(f: &Fixture, refresh: &Arc<InstalledBundleRefresh>, id: &str) {
    for (mode, paid, success) in [
        ("once", 1, true),
        ("twice", 2, true),
        ("large-prompt", 1, true),
        ("long-output", 0, true),
        ("fail", 1, true),
        ("paid-fail", 1, false),
        ("paid-none", 1, false),
        ("repeat", 1, false),
        ("invalid", 0, false),
        ("dup", 0, false),
        ("none", 0, false),
        ("limit", 0, false),
    ] {
        summary_case(f, refresh, id, mode, paid, success).await;
    }
    select(f, id, "model-request", "on_failure = 'builtin'");
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        FakeStep::text_round("one"),
        FakeStep::tool_round("rewrite", json!({"summary":"self summary"})),
        FakeStep::text_round("two"),
    ]));
    let engine = test_engine(f, provider.clone()).with_module_source(refresh.clone());
    let s = session(f, &engine, None).await;
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    engine.admit_user_prompt(s, "first".into()).await.unwrap();
    engine
        .run_turn(s, &agent, CancellationToken::new())
        .await
        .unwrap();
    engine.admit_user_prompt(s, "second".into()).await.unwrap();
    let err = engine
        .run_turn(s, &agent, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("compaction plan: invalid module decision"),
        "{err}"
    );
    assert_eq!(provider.requests().len(), 2);
    assert!(!engine.replay(s).await.unwrap().iter().any(|row| matches!(
        row.event,
        Event::ContextCompacted { .. }
            | Event::UsageRecorded {
                purpose: UsagePurpose::Compaction,
                ..
            }
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_summary_exchange() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    summaries(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_summary_exchange() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    summaries(&f, &refresh, PROCESS).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn must_receive_one_terminal_and_clean_eof() {
    for (fault, paid) in [
        ("missing terminal", 1),
        ("double fold", 0),
        ("item after fold", 0),
    ] {
        let f = Fixture::build_without_direct_load().await;
        let (refresh, _) = install(&f, &process_variant(&f, "pure", 65536, fault)).await;
        summary_case(&f, &refresh, PROCESS, fault, paid, false).await;
    }
}

async fn large_history(f: &Fixture, refresh: &Arc<InstalledBundleRefresh>, id: &str) {
    for (mode, first, second) in [
        ("large", "x".repeat(17_000_000) + "終", "second".into()),
        (
            "multi",
            "x".repeat(8_500_000) + "終",
            "y".repeat(8_500_000) + "終",
        ),
    ] {
        select(f, id, mode, "");
        let (engine, _) = configured(f, refresh, vec![]);
        let s = history(f, &engine, &first, &second).await;
        engine.summarize_session(s).await.unwrap();
        assert!(
            marker(&engine, s)
                .await
                .contains(&format!("<summary>\n{mode}\n</summary>"))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_large_plans() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    large_history(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_large_plans() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    large_history(&f, &refresh, PROCESS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_instance_and_user_options_are_pinned_across_reload() {
    use crate::app::engine_modules::wire;
    use hya_engine::modules::EngineModules;

    let f = Fixture::build_without_direct_load().await;
    let (refresh, registry) = install(&f, &prepare("engine", "apis, services")).await;
    select(&f, NATIVE, "extract", "");
    let cfg = std::fs::read_to_string(refresh.config_file()).unwrap();
    let invalid = |from, to| std::fs::write(refresh.config_file(), cfg.replace(from, to)).unwrap();
    invalid("by_id", "official");
    assert!(refresh.bind(f.root, &Arc::default()).await.is_err());
    invalid("history", "context");
    assert!(refresh.bind(f.root, &Arc::default()).await.is_err());
    std::fs::write(refresh.config_file(), &cfg).unwrap();
    let direct = Arc::new(EngineModules {
        compaction: Some(Arc::new(Extract)),
        ..Default::default()
    });
    let error = refresh.bind(f.root, &direct).await.err().unwrap();
    assert!(error.contains("conflicts"));

    let dir = f._dir.path();
    std::fs::create_dir_all(dir.join("bundles/test")).unwrap();
    std::fs::create_dir_all(dir.join(".hya")).unwrap();
    let file = dir.join("bundles/test/bus-engine.toml");
    std::fs::write(
        &file,
        "secret = 'x'\n[compaction]\nprefix='old'\nmode='fail'",
    )
    .unwrap();
    std::fs::write(
        dir.join(".hya/config.toml"),
        format!("[bundles.{NATIVE:?}.compaction]\nmode = 'fail'\nprefix = 'project'"),
    )
    .unwrap();
    let (engine, _) = configured(
        &f,
        &refresh,
        vec![FakeStep::text_round("one"), FakeStep::text_round("two")],
    );
    let old = history(&f, &engine, "first", "second").await;
    let runtime = engine.runtime_registry();
    let decide = runtime
        .active_snapshot()
        .bind_pure(NATIVE, &wire::compaction_decide())
        .unwrap();
    let plan = runtime
        .active_snapshot()
        .bind_pure_stream(NATIVE, &wire::compaction_plan())
        .unwrap();
    assert!(decide.same_instance(&plan));

    std::fs::create_dir_all(dir.join("profiles")).unwrap();
    std::fs::write(
        dir.join("profiles/default.toml"),
        format!("[bundles.{NATIVE:?}.compaction]\nprefix = 'new'"),
    )
    .unwrap();
    registry.uninstall(NATIVE).await.unwrap();
    install_host_peer(
        &registry,
        &prepare_revision("engine", "apis, services", "_new"),
        3,
    )
    .await;
    refresh.refresh_explicit(&runtime).await.unwrap();
    let new_plan = runtime
        .active_snapshot()
        .bind_pure_stream(NATIVE, &wire::compaction_plan())
        .unwrap();
    assert!(!decide.same_instance(&new_plan));
    drop((decide, plan, new_plan));
    let new = history(&f, &engine, "first", "second").await;
    let (a, b) = tokio::join!(engine.summarize_session(old), engine.summarize_session(new));
    a.unwrap();
    b.unwrap();
    assert!(marker(&engine, old).await.contains("old first"));
    assert!(marker(&engine, new).await.contains("new first"));
    invalid("history", "context");
    refresh.refresh_module_grants().await;
    assert!(engine.summarize_session(old).await.is_err());
    assert!(engine.summarize_session(new).await.is_err());
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_borrow_a_method_from_another_candidate() {
    for (mode, variant, failed) in [
        ("pure", "missing plan", "plan"),
        ("pure", "wrong plan", "plan"),
        ("scoped", "", "decide"),
    ] {
        let f = Fixture::build_without_direct_load().await;
        let (refresh, registry) = install(&f, &process_variant(&f, mode, 65536, variant)).await;
        install_host_peer(&registry, &prepare("engine", "apis, services"), 3).await;
        refresh
            .refresh_explicit(&f.engine.runtime_registry())
            .await
            .unwrap();
        select(&f, PROCESS, "extract", "on_failure = 'builtin'");
        let err = refresh.bind(f.root, &Arc::default()).await.err().unwrap();
        assert!(err.contains(PROCESS) && err.contains(failed), "{err}");
        select(&f, NATIVE, "extract", "");
        assert!(refresh.bind(f.root, &Arc::default()).await.is_ok());
    }
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdrawing_history_during_a_plan_prevents_commit() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    select(&f, PROCESS, "block", "on_failure = 'builtin'");
    let (engine, provider) = configured(&f, &refresh, vec![]);
    let s = history(&f, &engine, "first", "second").await;
    let (result, ()) = tokio::join!(engine.summarize_session(s), async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !f._dir.path().join("started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(refresh.config_file(), "schema_version=3").unwrap();
        refresh.refresh_module_grants().await;
    });
    assert!(result.is_err());
    assert!(
        !engine
            .replay(s)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(r.event, Event::ContextCompacted { .. }))
    );
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_plan_can_carry_the_last_generated_handoff() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    select(&f, NATIVE, "previous", "");
    let (engine, provider) = configured(&f, &refresh, vec![FakeStep::text_round("three")]);
    let s = history(&f, &engine, "first", "second").await;
    engine.summarize_session(s).await.unwrap();
    engine.admit_user_prompt(s, "third".into()).await.unwrap();
    engine
        .run_turn(
            s,
            &crate::fixtures::agent("build", "fake", f._dir.path().into()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    engine.summarize_session(s).await.unwrap();
    assert_eq!(provider.requests().len(), 3);
    let log = engine.replay(s).await.unwrap();
    assert!(log.iter().any(|row| matches!(&row.event, Event::TextDelta {delta,..}
        if delta.contains("Previous assistant summary") && delta.contains("<summary>\nbefore\n</summary>"))));
}

async fn pressure_limits(f: &Fixture, refresh: &Arc<InstalledBundleRefresh>, id: &str) {
    use hya_domain::domain::{context::ReasoningReplayPolicy, context_tokens::TokenAccountingMode};
    use hya_engine::modules::CompactionWindow;
    let input = CompactionInput {
        model: &ModelRef::new("fake"),
        window: CompactionWindow {
            effective_tokens: 100_000,
            physical_tokens: Some(200_000),
            usage_reporting: true,
            accounting: TokenAccountingMode::Auto,
            reasoning_replay: ReasoningReplayPolicy::None,
            sends_tool_images: false,
        },
        overhead_tokens: 4096,
        used: 76_000,
    };
    for (mode, size, result) in [
        ("zero", 0, Ok(0)),
        ("fail-decide", 0, Err(ModuleError::ExecutionFailed)),
        ("bad-decide", 0, Err(ModuleError::InvalidDecision)),
        ("extract", 750_000, Ok(70_000)),
        (
            "extract",
            819_200,
            if id == NATIVE {
                Ok(70_000)
            } else {
                Err(ModuleError::InvalidDecision)
            },
        ),
        ("extract", 0, Ok(70_000)),
    ] {
        select(f, id, mode, "");
        if size > 0 {
            use std::io::Write;
            let mut output = std::fs::OpenOptions::new()
                .append(true)
                .open(refresh.config_file())
                .unwrap();
            writeln!(output, "prefix = '{}'", "x".repeat(size)).unwrap();
        }
        let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
        let policy = table.compaction.as_ref().unwrap();
        let threshold = policy.decide(&input).await.map(|d| d.compact_above);
        assert_eq!(threshold, result, "{id} {mode} {size}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_decide_handles_attachments() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    pressure_limits(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_decide_accounts_for_the_whole_envelope() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    pressure_limits(&f, &refresh, PROCESS).await;
}

#[cfg(feature = "builtins")]
#[path = "fold_cost.rs"]
mod cost;
