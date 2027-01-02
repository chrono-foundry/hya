//! Boundaries of automatic policy and the existing rewriter chain.
#![allow(clippy::unwrap_used)]
use super::fixture::*;
use super::*;
use crate::modules::{Compaction, CompactionDecision, ModuleError};
use futures::future::BoxFuture;
use hya_domain::domain::ModelRef;
use std::sync::Mutex;

struct Policy {
    decision: CompactionDecision,
    calls: Mutex<Vec<(CompactionWindow, u64, usize)>>,
}

impl Policy {
    fn new(compact_above: u64, checkpoint_at: Option<u64>) -> Self {
        Self {
            decision: CompactionDecision {
                compact_above,
                checkpoint_at,
            },
            calls: Mutex::default(),
        }
    }
}
impl Compaction for Policy {
    fn decide<'a>(
        &'a self,
        input: &'a CompactionInput<'_>,
    ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
        assert_eq!(input.model.as_str(), "p/m");
        self.calls
            .lock()
            .unwrap()
            .push((input.window, input.used, input.overhead_tokens));
        Box::pin(async { Ok(self.decision) })
    }
}

struct Recording(MemLog, Mutex<Vec<CompactionStrategy>>);
impl crate::tool::rewrite::SessionLog for Recording {
    fn projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        self.0.projection(session)
    }
    fn append<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        self.1
            .lock()
            .unwrap()
            .extend(events.iter().filter_map(|e| match e {
                Event::ContextCompacted { strategy, .. } => Some(*strategy),
                _ => None,
            }));
        self.0.append(session, events)
    }
}

#[derive(Default)]
struct Stage {
    pressure: Mutex<Vec<Option<Pressure>>>,
    edit: Option<Event>,
}
impl Rewriter for Stage {
    fn before_round<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
        Box::pin(async move {
            self.pressure.lock().unwrap().push(cx.pressure);
            if let Some(edit) = &self.edit {
                cx.log.append(cx.session, vec![edit.clone()]).await?;
            }
            Ok(self.edit.is_some())
        })
    }
    fn rewrite_now<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
        self.before_round(cx)
    }
}

#[tokio::test]
async fn checkpoint_is_inclusive_and_compaction_is_strict_after_rounding() {
    let model = ModelRef::new("p/m");
    let transcript = MemTranscript(model.clone());
    for (window, used, checkpoint, over) in [
        (100, 59, false, false),
        (100, 60, true, false),
        (100, 80, true, false),
        (100, 81, true, true),
        (101, 60, false, false),
        (101, 61, true, false),
        (101, 80, true, false),
        (101, 81, true, true),
    ] {
        let (s, message) = (SessionId::new(), MessageId::new());
        let log = MemLog(Mutex::default());
        log.push(crate::events::started(s, message, Role::Assistant));
        let proj = log.snap();
        let cx = RewriteCtx {
            window: Some(model_window(window, false)),
            overhead_tokens: used,
            todo_offered: true,
            ..context(s, message, &model, &proj, &log, &transcript)
        };
        let stage = Arc::new(Stage::default());
        let chain: [Arc<dyn Rewriter>; 1] = [stage.clone()];
        // There is no foldable history. Only a reminder can change the view.
        assert_eq!(before_round(cx, &chain).await.unwrap(), checkpoint);
        let measured = stage.pressure.lock().unwrap()[0].unwrap();
        assert_eq!(
            measured,
            Pressure {
                used: used as u64,
                threshold: 80
            }
        );
        assert_eq!(measured.over(), over);
        let after = log.snap();
        assert_eq!(
            after.session.messages.iter().any(is_criteria_checkpoint),
            checkpoint
        );
        if checkpoint {
            assert!(
                !before_round(
                    RewriteCtx {
                        projection: &after,
                        ..cx
                    },
                    &[]
                )
                .await
                .unwrap()
            );
        }
    }
}

#[tokio::test]
async fn later_rewriters_remeasure_usage_without_reselecting_thresholds() {
    let model = ModelRef::new("p/m");
    let transcript = MemTranscript(model.clone());
    let w = model_window(100_000, true);
    for after in [70_000, 71_000] {
        let s = SessionId::new();
        let log = MemLog(Mutex::default());
        let (u1, a2) = seed_two_turns(s, &log);
        let small = log.snap();
        let first = &small.session.messages[0].parts[0];
        let edit = |text| Event::TextReplace {
            session: s,
            message: u1,
            part: first.id(),
            text,
        };
        let short = collect_text(std::slice::from_ref(first));
        log.push(edit("x".repeat(30_000)));
        let proj = log.snap();
        let cx = context(s, a2, &model, &proj, &log, &transcript);
        let overhead = after - measure(&cx, &small, w, true).await.unwrap();
        let cx = RewriteCtx {
            window: Some(w),
            overhead_tokens: overhead as usize,
            ..cx
        };
        let initial = measure(&cx, &proj, w, false).await.unwrap();
        assert!(initial > 70_000);
        let policy = Arc::new(Policy::new(70_000, None));
        let first = Arc::new(Stage::default());
        let reduce = Arc::new(Stage {
            edit: Some(edit(short)),
            ..Default::default()
        });
        let last = Arc::new(Stage::default());
        let chain: [Arc<dyn Rewriter>; 3] = [first.clone(), reduce.clone(), last.clone()];
        assert!(
            run_rewrite(
                cx,
                &chain,
                None,
                false,
                Some(&CompactionModule::Direct(policy.clone())),
                Some(128_000),
                None
            )
            .await
            .unwrap()
        );
        let calls = policy.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (input, used, fixed) = calls[0];
        assert_eq!(
            (input.effective_tokens, input.physical_tokens),
            (100_000, Some(128_000))
        );
        assert_eq!(input.accounting, TokenAccountingMode::Estimate);
        assert!(input.usage_reporting);
        assert_eq!((used, fixed), (initial, overhead as usize));
        for (stage, used) in [(first, initial), (reduce, initial), (last, after)] {
            assert_eq!(
                *stage.pressure.lock().unwrap(),
                [Some(Pressure {
                    used,
                    threshold: 70_000
                })]
            );
        }
        let folded = log.snap();
        assert_eq!(
            head_marker(compacted_messages(&folded)).is_some(),
            after > 70_000
        );
    }
}

#[tokio::test]
async fn no_window_and_manual_skip_decide_and_reject_invalid_thresholds_before_rewriters() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    let (_, message) = seed_two_turns(s, &log);
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let stage = Arc::new(Stage::default());
    let chain: [Arc<dyn Rewriter>; 1] = [stage.clone()];
    let policy = Arc::new(Policy::new(0, None));
    let cx = context(s, message, &model, &proj, &log, &transcript);
    for window in [None, Some(model_window(0, true))] {
        assert!(
            !run_rewrite(
                RewriteCtx { window, ..cx },
                &chain,
                None,
                false,
                Some(&CompactionModule::Direct(policy.clone())),
                None,
                None
            )
            .await
            .unwrap()
        );
    }
    let cx = RewriteCtx {
        window: Some(model_window(100, false)),
        ..cx
    };
    for invalid in [Policy::new(101, None), Policy::new(80, Some(101))] {
        assert!(
            run_rewrite(
                cx,
                &chain,
                None,
                false,
                Some(&CompactionModule::Direct(Arc::new(invalid))),
                None,
                None
            )
            .await
            .is_err()
        );
    }
    assert!(
        run_rewrite(
            cx,
            &chain,
            None,
            true,
            Some(&CompactionModule::Direct(policy.clone())),
            None,
            None
        )
        .await
        .unwrap()
    );
    let calls = stage.pressure.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(&calls[..2], &[None, None]);
    assert_eq!(calls[2].unwrap().threshold, 0);
    assert!(policy.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn zero_is_a_real_threshold_and_an_absent_checkpoint_disables_reminders() {
    let (s, message, model) = (SessionId::new(), MessageId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    log.push(crate::events::started(s, message, Role::Assistant));
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let policy = Arc::new(Policy::new(0, None));
    let stage = Arc::new(Stage::default());
    let chain: [Arc<dyn Rewriter>; 1] = [stage.clone()];
    for overhead_tokens in [0, 90] {
        let cx = RewriteCtx {
            window: Some(model_window(100, false)),
            overhead_tokens,
            todo_offered: true,
            ..context(s, message, &model, &proj, &log, &transcript)
        };
        assert!(
            !run_rewrite(
                cx,
                &chain,
                None,
                false,
                Some(&CompactionModule::Direct(policy.clone())),
                Some(0),
                None
            )
            .await
            .unwrap()
        );
    }
    let readings = stage.pressure.lock().unwrap();
    assert_eq!(
        readings
            .iter()
            .map(|v| v.unwrap().over())
            .collect::<Vec<_>>(),
        [false, true]
    );
    assert!(
        policy
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(w, _, _)| w.physical_tokens.is_none())
    );
}

#[tokio::test]
async fn manual_stops_at_first_native_marker_without_dispatching_the_remaining_chain() {
    let (s, model) = (SessionId::new(), ModelRef::new("p/m"));
    let log = MemLog(Mutex::default());
    let (_, message) = seed_two_turns(s, &log);
    let proj = log.snap();
    let transcript = MemTranscript(model.clone());
    let before = Arc::new(Stage::default());
    let after = Arc::new(Stage::default());
    let cx = RewriteCtx {
        window: Some(model_window(100_000, true)),
        models: Some(&FakeSummarizer(Some("native".into()))),
        ..context(s, message, &model, &proj, &log, &transcript)
    };
    assert!(
        rewrite_now(
            cx,
            &[before.clone(), Arc::new(NativeRewriter), after.clone()]
        )
        .await
        .unwrap()
    );
    assert_eq!(before.pressure.lock().unwrap()[0].unwrap().threshold, 0);
    assert!(after.pressure.lock().unwrap().is_empty());
    let result = log.snap();
    let visible = compacted_messages(&result);
    assert_eq!(summary(&visible[0]).as_deref(), Some("native"));
    assert_eq!(visible.iter().filter(|m| m.role == Role::System).count(), 1);
}

#[tokio::test]
async fn an_automatic_native_marker_that_is_short_enough_spares_the_host_fold() {
    let model = ModelRef::new("p/m");
    let transcript = MemTranscript(model.clone());
    let s = SessionId::new();
    let log = Recording(MemLog(Mutex::default()), Mutex::default());
    // The marker keeps only the first part of the long user message.
    log.0.push_user(s, "x".repeat(30_000));
    let (_, message) = seed_two_turns(s, &log.0);
    let proj = log.0.snap();
    let cx = RewriteCtx {
        window: Some(model_window(4_000, false)),
        models: Some(&FakeSummarizer(Some("native".into()))),
        ..context(s, message, &model, &proj, &log, &transcript)
    };
    assert!(before_round(cx, &[Arc::new(NativeRewriter)]).await.unwrap());
    assert_eq!(*log.1.lock().unwrap(), [CompactionStrategy::Native]);
}
