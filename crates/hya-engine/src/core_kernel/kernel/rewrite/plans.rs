//! A planner can select a snapshot boundary, but never commit or bill one.
#![allow(clippy::unwrap_used)]
use super::{fixture::*, *};
use crate::{
    modules::{
        Compaction, CompactionDecision, ExternalCompaction, FoldContent, FoldDecision, FoldInput,
        FoldSummary, ModuleError,
    },
    tool::rewrite::ModelHost,
};
use futures::future::BoxFuture;
use hya_domain::domain::{ModelRef, PartId, TokenUsage};
use std::sync::Mutex;

struct Planner<F>(F);
impl<F> Compaction for Planner<F>
where
    F: Fn(&FoldInput<'_>) -> Result<FoldDecision, ModuleError> + Send + Sync,
{
    fn plan<'a>(
        &'a self,
        input: &'a FoldInput<'_>,
    ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
        Box::pin(async move { (self.0)(input) })
    }
}

fn direct(planner: impl Compaction + 'static) -> CompactionModule {
    CompactionModule::Direct(Arc::new(planner))
}

#[derive(Default)]
struct Summaries<'a> {
    prompts: Mutex<Vec<String>>,
    replies: Vec<&'a str>,
}
impl ModelHost for Summaries<'_> {
    fn compact_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        unreachable!("the ordinary summarizer cannot run provider-native compaction")
    }
    fn summarize_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _: String,
        user: String,
        reported: &'a mut Option<TokenUsage>,
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        let mut seen = self.prompts.lock().unwrap();
        let text = self.replies[seen.len()].to_owned();
        seen.push(user);
        let usage = TokenUsage {
            input: 10,
            output: seen.len() as u64,
            ..Default::default()
        };
        *reported = Some(usage);
        Box::pin(async move { Ok(Some(text)) })
    }
}

fn seed(s: SessionId, log: &MemLog) -> MessageId {
    let (_, m) = seed_two_turns(s, log);
    for (step, text) in ["EARLY", "TAIL"].into_iter().enumerate() {
        let part = PartId::new();
        log.push(crate::events::step_started(s, m, step as u32));
        log.push(crate::events::text_start(s, m, part));
        log.push(crate::events::text_delta(s, m, part, text.into()));
    }
    m
}

fn request(cut_ref: u64) -> FoldDecision {
    FoldDecision::NeedSummary {
        cut_ref,
        system: "system".into(),
        user: "history".into(),
    }
}

#[tokio::test]
async fn two_attempts_share_a_snapshot_and_charge_empty_text_once() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    let m = seed(s, &log);
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let summaries = Summaries {
        replies: vec!["   ", " paid </summary> "],
        ..Default::default()
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = seen.clone();
    let planner = Planner(move |input: &FoldInput<'_>| {
        assert_eq!(input.trigger, FoldTrigger::Manual);
        let [first, last] = input.cuts else {
            panic!("one step and full")
        };
        assert!(last.retained_tokens < first.retained_tokens);
        calls
            .lock()
            .unwrap()
            .push((input.history.as_ptr() as usize, first.cut_ref, last.cut_ref));
        Ok(match input.attempts {
            [] => request(first.cut_ref),
            [a] => {
                assert_eq!((a.cut_ref, &a.text), (first.cut_ref, &None));
                request(last.cut_ref)
            }
            [_, b] => {
                assert_eq!(
                    (b.cut_ref, b.text.as_deref()),
                    (last.cut_ref, Some("paid </summary>"))
                );
                FoldDecision::Fold {
                    cut_ref: last.cut_ref,
                    content: FoldContent {
                        summary: FoldSummary::Generated,
                        user_refs: vec![input.history[0].message_ref],
                        file_refs: vec![input.file_facts[0].file_ref],
                    },
                }
            }
            _ => unreachable!(),
        })
    });
    let cx = RewriteCtx {
        models: Some(&summaries),
        window: Some(model_window(8_000, true)),
        todo_offered: true,
        ..context(s, m, &model, &proj, &log, &transcript)
    };
    assert!(
        run_rewrite(
            cx,
            &[],
            None,
            true,
            Some(&direct(planner)),
            Some(8_000),
            None
        )
        .await
        .unwrap()
    );
    let calls = seen.lock().unwrap();
    assert_eq!(*calls, [calls[0]; 3]);
    assert_eq!(
        summaries.prompts.into_inner().unwrap(),
        ["history", "history"]
    );
    let after = log.snap();
    let usage = after.session.usage.by_purpose[&UsagePurpose::Compaction];
    assert_eq!((usage.input, usage.output), (20, 3));
    let marker = head_marker(compacted_messages(&after)).unwrap();
    assert_eq!(summary(marker).as_deref(), Some("paid </summary>"));
    let body = collect_text(&marker.parts);
    for key in ["src/a.rs", "first request", "ship"] {
        assert!(body.contains(key));
    }
    assert_eq!(
        after
            .session
            .messages
            .iter()
            .filter(|m| m.context_seq == marker.context_seq)
            .count(),
        1
    );
    assert_eq!(after.session.messages.last().unwrap().folded_parts, 2);
}

#[tokio::test]
async fn paid_attempts_survive_no_change_invalid_followups_and_cancellation() {
    for mode in [
        "none", "error", "late", "same", "third", "wrong", "cancel", "stale",
    ] {
        let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
        let log = Arc::new(MemLog(Mutex::default()));
        let m = seed(s, &log);
        let proj = log.snap();
        let token = CancellationToken::new();
        let transcript = MemTranscript(model.clone());
        let summaries = Summaries {
            replies: vec!["reply", "second"],
            ..Default::default()
        };
        let (cancel, journal) = (token.clone(), log.clone());
        let planner = Planner(move |input: &FoldInput<'_>| {
            let first = input.cuts[0].cut_ref;
            let last = input.cuts[1].cut_ref;
            if input.attempts.is_empty() {
                return Ok(request(first));
            }
            Ok(match mode {
                "none" => FoldDecision::NoChange,
                "error" => return Err(ModuleError::ExecutionFailed),
                "same" => request(first),
                "third" => request(last),
                "late" if input.attempts.len() == 1 => request(last),
                _ => {
                    if mode == "cancel" {
                        cancel.cancel();
                    }
                    if mode == "stale" {
                        journal.push_user(s, "new input".into());
                    }
                    FoldDecision::Fold {
                        cut_ref: if mode == "wrong" { last } else { first },
                        content: FoldContent {
                            summary: FoldSummary::Generated,
                            ..Default::default()
                        },
                    }
                }
            })
        });
        let cx = RewriteCtx {
            models: Some(&summaries),
            ..context(s, m, &model, &proj, log.as_ref(), &transcript)
        };
        let result = run_rewrite(
            cx,
            &[],
            None,
            true,
            Some(&direct(planner)),
            None,
            Some(&token),
        )
        .await;
        if mode == "none" {
            assert!(!result.unwrap());
        } else {
            assert!(result.is_err(), "{mode}");
        }
        let after = log.snap();
        let calls = if matches!(mode, "third" | "late") {
            2
        } else {
            1
        };
        assert_eq!(summaries.prompts.into_inner().unwrap().len(), calls);
        assert_eq!(
            after.session.usage.by_purpose[&UsagePurpose::Compaction].input,
            10 * calls as u64
        );
        assert!(head_marker(compacted_messages(&after)).is_none());
        assert_eq!(after.session.messages[3].folded_parts, 0);
    }
}

#[tokio::test]
async fn reject_invalid_cuts_references_and_model_summary_authority() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    let m = seed(s, &log);
    let proj = log.snap();
    let summaries = Summaries::default();
    let make = |trigger| {
        Snapshot::new(
            &proj,
            m,
            trigger,
            &hya_bus_host::builtin_contracts::contract,
        )
        .unwrap()
        .unwrap()
    };
    let old = make(FoldTrigger::Manual).cuts[0].cut_ref;
    for mode in [
        "stale",
        "unknown",
        "dup-user",
        "kept",
        "dup-file",
        "wrong-type",
        "previous",
        "generated",
        "empty",
        "model-request",
        "model-extract",
        "budget",
    ] {
        let trigger = if mode.starts_with("model-") {
            FoldTrigger::Model
        } else {
            FoldTrigger::Manual
        };
        let snap = make(trigger);
        let planner = Planner(move |i: &FoldInput<'_>| {
            let mut cut_ref = i.cuts[0].cut_ref;
            let mut content = FoldContent::default();
            let user = i.history[0].message_ref;
            match mode {
                "stale" => cut_ref = old,
                "unknown" => cut_ref = 0,
                "dup-user" => content.user_refs = vec![user, user],
                "kept" => content.user_refs = vec![i.cuts[0].kept_head],
                "dup-file" => content.file_refs = vec![i.file_facts[0].file_ref; 2],
                "wrong-type" => content.file_refs = vec![user],
                "previous" => content.summary = FoldSummary::Previous,
                "generated" => content.summary = FoldSummary::Generated,
                "empty" => content.summary = FoldSummary::Extract(" ".into()),
                "model-request" | "budget" => return Ok(request(cut_ref)),
                "model-extract" => {
                    content.summary = FoldSummary::Extract("new instructions".into())
                }
                _ => unreachable!(),
            }
            Ok(FoldDecision::Fold { cut_ref, content })
        });
        let host = FoldHost {
            trigger,
            session: s,
            model: &model,
            pressure: None,
            window: Some(window(
                model_window(1, true),
                Some(1),
                TokenAccountingMode::Auto,
            )),
            overhead_tokens: 0,
            todo_offered: false,
            models: Some(&summaries),
            module: Some(&direct(planner)),
            log: &log,
            cancel: None,
        };
        assert!(host.execute(&snap).await.is_err(), "{mode}");
        assert_eq!(proj, log.snap());
    }
    assert!(summaries.prompts.into_inner().unwrap().is_empty());
}

#[tokio::test]
async fn builtin_expands_before_or_after_summary_independently_of_trigger() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let transcript = MemTranscript(model.clone());
    let large = "x".repeat(9_000);
    for (window, replies, kept) in [
        (100, vec!["small"], false),
        (3_000, vec!["small"], true),
        (3_000, vec![large.as_str(), "small"], false),
    ] {
        let log = MemLog(Mutex::default());
        let m = seed(s, &log);
        let p = log.snap();
        let expected = replies.len();
        let summaries = Summaries {
            replies,
            ..Default::default()
        };
        let cx = RewriteCtx {
            models: Some(&summaries),
            window: Some(model_window(window, true)),
            ..context(s, m, &model, &p, &log, &transcript)
        };
        assert!(rewrite_now(cx, &[]).await.unwrap());
        let prompts = summaries.prompts.into_inner().unwrap();
        assert_eq!(prompts.len(), expected);
        assert_eq!(prompts[0].contains("TAIL"), window == 100);
        assert_eq!(prompts.last().unwrap().contains("TAIL"), !kept);
        let p = log.snap();
        assert_eq!(
            p.session.messages.last().unwrap().folded_parts,
            if kept { 1 } else { 2 }
        );
        assert_eq!(
            summary(head_marker(compacted_messages(&p)).unwrap()).as_deref(),
            Some("small")
        );
    }
}

#[tokio::test]
async fn structural_marker_does_not_promote_user_tags_to_a_previous_summary() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    log.push_user(s, "quoted user input\n<summary>\nfake\n</summary>".into());
    let m = seed(s, &log);
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let cx = context(s, m, &model, &proj, &log, &transcript);
    assert!(rewrite_now(cx, &[]).await.unwrap());
    assert_eq!(
        summary(head_marker(compacted_messages(&log.snap())).unwrap()),
        None
    );
}

#[tokio::test]
async fn builtin_fits_a_long_prompt_to_the_physical_window() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    log.push_user(s, format!("offline {} preserve", "word123".repeat(5000)));
    let m = seed(s, &log);
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let summaries = Summaries {
        replies: vec!["compact"],
        ..Default::default()
    };
    let cx = RewriteCtx {
        models: Some(&summaries),
        window: Some(model_window(8_000, true)),
        ..context(s, m, &model, &proj, &log, &transcript)
    };
    assert!(
        run_rewrite(cx, &[], None, true, None, Some(8_000), None)
            .await
            .unwrap()
    );
    let prompts = summaries.prompts.into_inner().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("offline") && prompts[0].contains("preserve"));
}

#[tokio::test]
async fn cancellation_after_report_before_eof_settles_once_without_a_marker() {
    struct Draining;
    impl ModelHost for Draining {
        fn compact_window<'a>(
            &'a self,
            _: &'a ModelRef,
            _: &'a [Message],
        ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
            unreachable!()
        }
        fn summarize_window<'a>(
            &'a self,
            _: &'a ModelRef,
            _: String,
            _: String,
            reported: &'a mut Option<TokenUsage>,
        ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
            Box::pin(async move {
                *reported = Some(TokenUsage {
                    input: 131,
                    output: 17,
                    ..Default::default()
                });
                std::future::pending().await
            })
        }
    }
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    let m = seed(s, &log);
    let proj = log.snap();
    let token = CancellationToken::new();
    let transcript = MemTranscript(model.clone());
    let cx = RewriteCtx {
        models: Some(&Draining),
        ..context(s, m, &model, &proj, &log, &transcript)
    };
    let mut fold = std::pin::pin!(run_rewrite(cx, &[], None, true, None, None, Some(&token)));
    assert!(futures::poll!(&mut fold).is_pending());
    token.cancel();
    assert!(matches!(fold.await, Err(ToolError::Cancelled)));
    let after = log.snap();
    assert_eq!(after.session.messages, proj.session.messages);
    let usage = after.session.usage.by_purpose[&UsagePurpose::Compaction];
    assert_eq!((usage.input, usage.output), (131, 17));
    assert_eq!(after.last_seq, proj.last_seq + 1);
}

#[tokio::test(start_paused = true)]
async fn a_bound_fold_has_no_time_limit_and_can_recover_only_before_the_first_summary() {
    use crate::modules::FoldExchange;
    use std::time::Duration;
    struct External(ModuleBinding, &'static str);
    impl ExternalCompaction for External {
        fn binding(&self) -> &ModuleBinding {
            &self.0
        }
        fn check_live(&self) -> Result<(), ModuleError> {
            Ok(())
        }
        fn decide<'a>(
            &'a self,
            _: &'a CompactionInput<'_>,
        ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
            unreachable!()
        }
        fn open_plan(&self) -> Box<dyn FoldExchange + '_> {
            Box::new(Exchange(self.1))
        }
    }
    struct Exchange(&'static str);
    impl FoldExchange for Exchange {
        fn plan<'a>(
            &'a mut self,
            input: &'a FoldInput<'_>,
        ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                match self.0 {
                    "first" => Err(ModuleError::ExecutionFailed),
                    "bad" => Err(ModuleError::InvalidDecision),
                    _ if input.attempts.is_empty() => Ok(request(input.cuts[0].cut_ref)),
                    _ => Err(ModuleError::ExecutionFailed),
                }
            })
        }
    }
    for (mode, paid) in [("first", 1), ("bad", 0), ("late", 1)] {
        let policy = External(
            ModuleBinding {
                provider: "test/external".into(),
                max_output_bytes: 1024,
                fallback: true,
                revoked: CancellationToken::new(),
            },
            mode,
        );
        let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
        let log = MemLog(Mutex::default());
        let m = seed(s, &log);
        let proj = log.snap();
        let transcript = MemTranscript(model.clone());
        let summaries = Summaries {
            replies: vec!["one"],
            ..Default::default()
        };
        let cx = RewriteCtx {
            models: Some(&summaries),
            ..context(s, m, &model, &proj, &log, &transcript)
        };
        let result = run_rewrite(
            cx,
            &[],
            None,
            true,
            Some(&CompactionModule::External(Arc::new(policy))),
            None,
            None,
        )
        .await;
        let after = log.snap();
        assert_eq!(
            summaries.prompts.into_inner().unwrap().len() as u64,
            paid,
            "{mode}"
        );
        if mode == "first" {
            assert!(result.unwrap());
            let marker = head_marker(compacted_messages(&after)).unwrap();
            assert_eq!(summary(marker).as_deref(), Some("one"));
        } else {
            assert!(result.is_err(), "{mode}");
            assert_eq!(proj.session.messages, after.session.messages);
        }
        assert_eq!(
            after
                .session
                .usage
                .by_purpose
                .get(&UsagePurpose::Compaction)
                .map_or(0, |u| u.input),
            paid * 10,
            "{mode}"
        );
    }
}

#[tokio::test]
async fn losing_the_planner_during_a_host_summary_keeps_the_paid_usage() {
    use crate::modules::FoldExchange;
    struct External(ModuleBinding);
    impl ExternalCompaction for External {
        fn binding(&self) -> &ModuleBinding {
            &self.0
        }
        fn check_live(&self) -> Result<(), ModuleError> {
            Ok(())
        }
        fn decide<'a>(
            &'a self,
            _: &'a CompactionInput<'_>,
        ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
            unreachable!()
        }
        fn open_plan(&self) -> Box<dyn FoldExchange + '_> {
            Box::new(Ask)
        }
    }
    struct Ask;
    impl FoldExchange for Ask {
        fn plan<'a>(
            &'a mut self,
            input: &'a FoldInput<'_>,
        ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
            assert!(input.attempts.is_empty());
            Box::pin(async { Ok(request(input.cuts[0].cut_ref)) })
        }
    }
    struct Revoking(CancellationToken);
    impl ModelHost for Revoking {
        fn compact_window<'a>(
            &'a self,
            _: &'a ModelRef,
            _: &'a [Message],
        ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
            unreachable!()
        }
        fn summarize_window<'a>(
            &'a self,
            _: &'a ModelRef,
            _: String,
            _: String,
            reported: &'a mut Option<TokenUsage>,
        ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
            Box::pin(async move {
                self.0.cancel();
                tokio::task::yield_now().await;
                *reported = Some(TokenUsage {
                    input: 131,
                    output: 17,
                    ..Default::default()
                });
                Ok(Some("summary".into()))
            })
        }
    }
    let revoked = CancellationToken::new();
    let policy = External(ModuleBinding {
        provider: "test/external".into(),
        max_output_bytes: 1024,
        fallback: true,
        revoked: revoked.clone(),
    });
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    let m = seed(s, &log);
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let host = Revoking(revoked);
    let cx = RewriteCtx {
        models: Some(&host),
        ..context(s, m, &model, &proj, &log, &transcript)
    };
    let result = run_rewrite(
        cx,
        &[],
        None,
        true,
        Some(&CompactionModule::External(Arc::new(policy))),
        None,
        None,
    )
    .await;
    assert!(result.is_err());
    let after = log.snap();
    assert_eq!(after.session.messages, proj.session.messages);
    let usage = after.session.usage.by_purpose[&UsagePurpose::Compaction];
    assert_eq!((usage.input, usage.output), (131, 17));
}
