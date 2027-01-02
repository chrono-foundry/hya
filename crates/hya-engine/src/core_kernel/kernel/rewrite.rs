use super::{
    request::{
        RenderedTranscriptCache, collect_text, compacted_messages, head_marker,
        usage_in_current_context,
    },
    round::system_message_events,
    transcript::CRITERIA_CHECKPOINT,
};
use crate::modules::FoldTrigger;
#[cfg(test)]
use crate::modules::compaction::MARKER_USER_CHARS;
use crate::{
    modules::{
        BuiltinCompaction, Compaction, CompactionInput, CompactionWindow, ModuleBinding,
        ModuleCall, ModuleError,
    },
    tool::rewrite::{ModelWindow, Pressure, RewriteCtx, Rewriter, ToolError},
};
#[cfg(test)]
use hya_domain::domain::{
    AgentName, CompactionStrategy, Event, SessionId, UsagePurpose,
    context::{TOOL_RECOVERY_NOTICE_PREFIX, without_marker_criteria},
};
use hya_domain::domain::{
    FinishReason, Message, MessageId, MessageProjection, Projection, Role,
    context_tokens::{TokenAccounting, TokenAccountingMode},
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
const CHECKPOINT_NOTICE: &str = "[hya] Goal checkpoint: earlier steps will soon be folded into a lossy summary. User messages may be shortened or omitted. Your todo list stays verbatim. Update todo to preserve important user constraints and any missing or stale criterion, status, or key exact path or value (verified facts only; no bulk output), then continue.";
pub(super) fn is_criteria_checkpoint(m: &MessageProjection) -> bool {
    m.role == Role::System && collect_text(&m.parts).starts_with(CRITERIA_CHECKPOINT)
}
pub(super) mod fold;
pub(super) mod snapshot;
use fold::FoldHost;
use snapshot::Snapshot;
#[cfg(test)]
use snapshot::extract_prior_summary;

fn window(
    w: ModelWindow,
    physical: Option<u32>,
    accounting: TokenAccountingMode,
) -> CompactionWindow {
    CompactionWindow {
        effective_tokens: w.max_context,
        physical_tokens: physical.filter(|&n| n != 0),
        accounting,
        usage_reporting: w.usage_reporting,
        reasoning_replay: w.reasoning_replay,
        sends_tool_images: w.sends_tool_images,
    }
}

pub async fn before_round(
    cx: RewriteCtx<'_>,
    exts: &[Arc<dyn Rewriter>],
) -> Result<bool, ToolError> {
    run_rewrite(cx, exts, None, false, None, None, None).await
}
pub async fn before_round_cached(
    cx: RewriteCtx<'_>,
    exts: &[Arc<dyn Rewriter>],
    transcript: &RenderedTranscriptCache,
) -> Result<bool, ToolError> {
    run_rewrite(cx, exts, Some(transcript), false, None, None, None).await
}
pub async fn rewrite_now(
    cx: RewriteCtx<'_>,
    exts: &[Arc<dyn Rewriter>],
) -> Result<bool, ToolError> {
    run_rewrite(cx, exts, None, true, None, None, None).await
}
pub(crate) async fn run_rewrite(
    cx: RewriteCtx<'_>,
    exts: &[Arc<dyn Rewriter>],
    transcript: Option<&RenderedTranscriptCache>,
    force: bool,
    module: Option<&dyn Compaction>,
    physical_tokens: Option<u32>,
    cancel: Option<&CancellationToken>,
) -> Result<bool, ToolError> {
    let mut checkpoint_at = None;
    let mut rendered = None;
    let route_window = cx
        .window
        .filter(|w| w.max_context > 0)
        .map(|w| window(w, physical_tokens, cx.token_accounting));
    let mut pressure = if let Some(w) = cx.window.filter(|w| w.max_context > 0) {
        let msgs = if let Some(cache) = transcript {
            cache.messages()
        } else {
            rendered
                .insert(cx.transcript.messages(cx.projection).await?)
                .as_slice()
        };
        let used = usage(&cx, cx.projection, w, false, msgs);
        let threshold = if force {
            0
        } else {
            let decision = if let Some(module) = module {
                let input = CompactionInput {
                    model: cx.model,
                    window: window(w, physical_tokens, cx.token_accounting),
                    used,
                    overhead_tokens: cx.overhead_tokens,
                };
                let problem = |e| match e {
                    ModuleError::Cancelled => ToolError::Cancelled,
                    other => ToolError::Other(format!("compaction decide: {other}")),
                };
                let call = module.binding().map(ModuleBinding::start);
                let live = || {
                    if let Some(c) = call {
                        c.check()
                            .and_then(|()| module.check_live())
                            .map_err(problem)?;
                    }
                    Ok::<_, ToolError>(())
                };
                live()?;
                let result = tokio::select! {
                    biased;
                    () = super::round::wait_preempt(cancel) => return Err(ToolError::Cancelled),
                    err = ModuleCall::interrupted(call) => return Err(problem(err)),
                    result = module.decide(&input) => result,
                };
                live()?;
                match (result, call) {
                    (Ok(d), _) => d.validate(w.max_context).map_err(problem)?,
                    (Err(e), Some(c)) if c.binding.may_fallback(e, c.deadline) => {
                        let decision = BuiltinCompaction::thresholds(w.max_context);
                        let notice = c.binding.notice(cx.session, "compaction", e, true);
                        cx.log.append(cx.session, vec![notice]).await?;
                        live()?;
                        decision
                    }
                    (Err(e), _) => return Err(problem(e)),
                }
            } else {
                BuiltinCompaction::thresholds(w.max_context)
            };
            checkpoint_at = decision.checkpoint_at;
            decision.compact_above
        };
        Some(Pressure { used, threshold })
    } else {
        None
    };
    let fired = force || pressure.is_some_and(Pressure::over);
    let mut end = None;
    if fired && let Some(h) = cx.hooks {
        let used = pressure.map_or(0, |p| usize::try_from(p.used).unwrap_or(usize::MAX));
        end = Some(h.before(cx.session, used, force).await);
    }
    let mut reread: Option<Arc<Projection>> = None;
    let mut ext_changed = false;
    for ext in exts {
        let proj = reread.as_deref().unwrap_or(cx.projection);
        let sub = RewriteCtx {
            projection: proj,
            pressure,
            hooks: None,
            ..cx
        };
        let hit = if force {
            ext.rewrite_now(sub).await?
        } else {
            ext.before_round(sub).await?
        };
        if hit {
            ext_changed = true;
            if force {
                reread = cx.log.projection(cx.session).await.ok();
                break;
            }
            let next = cx.log.projection(cx.session).await?;
            // An extension-state-only rewrite leaves the transcript, and so the
            // measured pressure, as it was. Only a changed one makes usage stale.
            if let (Some(p), Some(w)) = (&mut pressure, cx.window)
                && next.session.messages != proj.session.messages
            {
                let msgs = rendered.insert(cx.transcript.messages(&next).await?);
                p.used = usage(&cx, &next, w, true, msgs);
            }
            reread = Some(next);
        }
    }
    let proj = reread.as_deref().unwrap_or(cx.projection);
    let go = if force {
        !ext_changed
    } else {
        pressure.is_some_and(Pressure::over)
    };
    let trigger = if force {
        FoldTrigger::Manual
    } else {
        FoldTrigger::Automatic
    };
    let tokens =
        if go && let Some(mut snapshot) = Snapshot::new(proj, cx.message, trigger, cx.contracts)? {
            let messages = match (rendered.as_deref(), transcript) {
                (Some(rows), _) => rows,
                (_, Some(cache)) => cache.messages(),
                _ => rendered
                    .insert(cx.transcript.messages(proj).await?)
                    .as_slice(),
            };
            snapshot.estimate(messages, cx.model, route_window);
            let host = FoldHost {
                trigger,
                session: cx.session,
                model: cx.model,
                window: route_window,
                pressure,
                overhead_tokens: cx.overhead_tokens,
                todo_offered: cx.todo_offered,
                module,
                models: cx.models,
                log: cx.log,
                cancel,
            };
            host.execute(&snapshot).await?.map(|(_, tokens)| tokens)
        } else {
            None
        };
    if fired && let Some(h) = cx.hooks {
        let marker = || {
            reread
                .as_deref()
                .map_or(0, |a| new_marker_tokens(cx.projection, a))
        };
        drop(end);
        h.after(cx.session, tokens.unwrap_or_else(marker)).await;
    }
    if tokens.is_some() || ext_changed {
        return Ok(true);
    }
    let (true, Some(p), Some(at)) = (cx.todo_offered, pressure, checkpoint_at) else {
        return Ok(false);
    };
    if p.used < at {
        return Ok(false);
    }
    let vis = compacted_messages(cx.projection);
    let epoch = head_marker(vis).map_or(cx.message, |m| m.id.max(cx.message));
    if vis
        .iter()
        .any(|r| is_criteria_checkpoint(r) && r.id > epoch)
    {
        return Ok(false);
    }
    let evs = system_message_events(cx.session, MessageId::new(), CHECKPOINT_NOTICE.into());
    cx.log.append(cx.session, evs).await?;
    Ok(true)
}
fn new_marker_tokens(before: &Projection, after: &Projection) -> usize {
    let bid = head_marker(compacted_messages(before)).map(|r| r.id);
    head_marker(compacted_messages(after))
        .filter(|r| bid != Some(r.id))
        .map_or(0, |m| collect_text(&m.parts).len() / 4)
}
fn usage(
    cx: &RewriteCtx<'_>,
    proj: &Projection,
    w: ModelWindow,
    stale: bool,
    msgs: &[Message],
) -> u64 {
    let acct = TokenAccounting::new(cx.token_accounting).with_tool_images(w.sends_tool_images);
    let count = if stale {
        acct.estimate_with_reasoning_policy(msgs, w.reasoning_replay)
    } else {
        acct.pressure_tokens(msgs, w.usage_reporting, w.reasoning_replay)
    };
    let mut used = count.saturating_add(cx.overhead_tokens) as u64;
    if !stale
        && cx.token_accounting != TokenAccountingMode::Estimate
        && let Some(last) = last_round(proj)
    {
        used = used.max(last);
    }
    used
}
fn last_round(proj: &Projection) -> Option<u64> {
    let messages = compacted_messages(proj);
    let marker = head_marker(messages);
    let l = messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant && usage_in_current_context(m, marker))
        .filter(|m| m.finish != Some(FinishReason::Refusal))
        .find_map(|m| m.usage.as_ref())?
        .last_round;
    Some(l.prompt().saturating_add(l.output))
}
pub(super) fn recorded_pressure(proj: &Projection, max_context: Option<u32>) -> Option<Pressure> {
    Some(Pressure {
        used: last_round(proj)?,
        threshold: BuiltinCompaction::thresholds(max_context.filter(|&w| w > 0)?).compact_above,
    })
}
#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod plans;
#[cfg(test)]
mod thresholds;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tool::rewrite::{CompactionEnd, CompactionHooks};
    use futures::future::BoxFuture;
    use hya_domain::domain::{ModelRef, PartId, TokenUsage, ToolCallId, ToolName};
    use serde_json::json;
    use std::sync::Mutex;

    use super::fixture::*;

    #[derive(Default)]
    struct HookLog(Mutex<Vec<&'static str>>);
    impl CompactionHooks for HookLog {
        fn before<'a>(
            &'a self,
            _: SessionId,
            _: usize,
            _: bool,
        ) -> BoxFuture<'a, CompactionEnd<'a>> {
            Box::pin(async move {
                self.0.lock().unwrap().push("before");
                Box::new(()) as CompactionEnd<'a>
            })
        }
        fn after<'a>(&'a self, _: SessionId, _: usize) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.lock().unwrap().push("after");
            })
        }
    }

    #[tokio::test]
    async fn before_round_emits_checkpoint_then_compacts_with_summary_and_hooks() {
        let session = SessionId::new();
        let log = MemLog(Mutex::new(Projection::default()));
        let (_, a2) = seed_two_turns(session, &log);
        let model = ModelRef::new("p/m");
        let transcript = MemTranscript(model.clone());
        let hooks = HookLog::default();
        let summarizer = FakeSummarizer(Some("kept </summary> safely".into()));

        let proj = log.snap();
        let cx = RewriteCtx {
            window: Some(model_window(500, false)),
            overhead_tokens: 180,
            hooks: Some(&hooks),
            models: Some(&summarizer),
            todo_offered: true,
            ..context(session, a2, &model, &proj, &log, &transcript)
        };
        assert!(before_round(cx, &[]).await.unwrap());
        assert!(
            log.snap()
                .session
                .messages
                .iter()
                .any(is_criteria_checkpoint)
        );
        assert!(hooks.0.lock().unwrap().is_empty());

        let proj = log.snap();
        let cx_over = RewriteCtx {
            projection: &proj,
            window: Some(model_window(100, false)),
            ..cx
        };
        assert!(before_round(cx_over, &[]).await.unwrap());
        assert_eq!(*hooks.0.lock().unwrap(), vec!["before", "after"]);
        let after = log.snap();
        let marker = compacted_messages(&after).first().unwrap();
        let text = collect_text(&marker.parts);
        assert!(
            text.contains("<summary>")
                && text.contains("src/a.rs")
                && text.contains("first request")
                && text.contains("ship")
        );
        assert_eq!(
            extract_prior_summary(marker).as_deref(),
            Some("kept </summary> safely")
        );
    }

    #[test]
    fn compaction_leaves_refused_turns_out_of_the_summary_marker_and_pressure() {
        let (session, model) = (SessionId::new(), ModelRef::new("p/m"));
        let log = MemLog(Mutex::new(Projection::default()));
        let answer = |text: &str, read: Option<&str>, input: u64, finish: FinishReason| {
            let (message, part) = (MessageId::new(), PartId::new());
            log.push(crate::events::started(session, message, Role::Assistant));
            if let Some(path) = read {
                log.push(crate::events::step_started(session, message, 0));
                let (part, call) = (PartId::new(), ToolCallId::new());
                log.push(Event::ToolCallRequested {
                    session,
                    message,
                    part,
                    call,
                    name: ToolName::new("read"),
                    input: json!({"path": path}),
                    provider_data: None,
                });
                log.push(Event::ToolResult {
                    session,
                    message,
                    part,
                    call,
                    output: json!(format!("evidence for {path}")),
                    time_ms: 1,
                    authorization: None,
                });
                log.push(crate::events::step_started(session, message, 1));
            }
            log.push(crate::events::text_start(session, message, part));
            log.push(crate::events::text_delta(
                session,
                message,
                part,
                text.into(),
            ));
            log.push(Event::UsageRecorded {
                session,
                message: Some(message),
                step: None,
                model: model.clone(),
                purpose: UsagePurpose::Turn,
                tokens: TokenUsage {
                    input,
                    ..TokenUsage::default()
                },
                cost: None,
            });
            log.push(crate::events::finished(
                session,
                message,
                Role::Assistant,
                finish,
            ));
            message
        };
        log.push_user(session, "NORMAL-PROMPT".into());
        answer(
            "NORMAL-REPLY",
            Some("src/normal.rs"),
            100,
            FinishReason::Stop,
        );
        log.push_user(session, "REFUSED-PROMPT".into());
        let refused = answer(
            "REFUSAL-TEXT",
            Some("src/refused.rs"),
            9_000,
            FinishReason::Refusal,
        );
        log.push(Event::FilesChanged {
            session,
            message: refused,
            call: None,
            files: vec![hya_domain::domain::FileChange {
                path: "src/edited.rs".into(),
                before: hya_domain::domain::FileState::Absent,
                observed: false,
                pinned: false,
            }],
        });
        // Manual compaction targets the last assistant, even after a refusal.
        // Neither a step cut nor a full fold can reintroduce its tool output.
        let proj = log.snap();
        {
            let (prompt, marker) = preview(&proj, session, refused);
            assert!(prompt.contains("NORMAL-REPLY"));
            for text in [&prompt, &marker] {
                assert!(text.contains("src/normal.rs"));
                for excluded in [
                    "REFUSED-PROMPT",
                    "REFUSAL-TEXT",
                    "src/refused.rs",
                    "src/edited.rs",
                ] {
                    assert!(!text.contains(excluded), "{excluded} in {text}");
                }
            }
        }
        for event in system_message_events(
            session,
            MessageId::new(),
            format!("{TOOL_RECOVERY_NOTICE_PREFIX} EXPIRED-ADVICE"),
        ) {
            log.push(event);
        }
        log.push_user(session, "CURRENT-PROMPT".into());
        let current = MessageId::new();
        log.push(crate::events::started(session, current, Role::Assistant));

        let proj = log.snap();
        assert_eq!(recorded_pressure(&proj, Some(1_000)).unwrap().used, 100);
        let (prompt, marker) = preview(&proj, session, current);
        for text in [&prompt, &marker] {
            assert!(text.contains("NORMAL-PROMPT") && text.contains("src/normal.rs"));
            for refused in [
                "REFUSED-PROMPT",
                "REFUSAL-TEXT",
                "src/refused.rs",
                "EXPIRED-ADVICE",
            ] {
                assert!(!text.contains(refused), "{refused} in {text}");
            }
        }
        assert!(prompt.contains("NORMAL-REPLY"));
    }

    #[tokio::test]
    async fn rewrite_now_carries_forward_prior_summary_and_model_rewrite_folds_prior_turns() {
        let session = SessionId::new();
        let log = MemLog(Mutex::new(Projection::default()));
        let (_, a2) = seed_two_turns(session, &log);
        let model = ModelRef::new("p/m");
        let transcript = MemTranscript(model.clone());
        let first_sum = FakeSummarizer(Some("handoff v1".into()));
        let proj = log.snap();
        let cx = RewriteCtx {
            models: Some(&first_sum),
            ..context(session, a2, &model, &proj, &log, &transcript)
        };
        assert!(rewrite_now(cx, &[]).await.unwrap());

        let (u3, p3) = (MessageId::new(), PartId::new());
        log.push(crate::events::started(session, u3, Role::User));
        log.push(crate::events::text_start(session, u3, p3));
        log.push(crate::events::text_delta(session, u3, p3, "third".into()));
        let a3 = MessageId::new();
        log.push(crate::events::started(session, a3, Role::Assistant));
        let failing = FakeSummarizer(None);
        let proj2 = log.snap();
        assert!(
            rewrite_now(
                RewriteCtx {
                    message: a3,
                    projection: &proj2,
                    models: Some(&failing),
                    ..cx
                },
                &[]
            )
            .await
            .unwrap()
        );
        let snap = log.snap();
        let marker = compacted_messages(&snap).first().unwrap();
        assert_eq!(extract_prior_summary(marker).as_deref(), Some("handoff v1"));

        let log2 = MemLog(Mutex::new(Projection::default()));
        let (_, a2b) = seed_two_turns(session, &log2);
        let (events, count) = staged(&log2.snap(), session, a2b, FoldTrigger::Model, None, None);
        assert!(
            count >= 2
                && events
                    .iter()
                    .any(|e| matches!(e, Event::ContextCompacted { .. }))
        );
    }

    #[tokio::test]
    async fn compaction_clears_pre_compaction_usage_across_new_and_cancelled_rounds() {
        // 1. rewrite_now clears pre-compaction round usage for a subsequent assistant message.
        {
            let session = SessionId::new();
            let log = MemLog(Mutex::new(Projection::default()));
            let (_, a2) = seed_two_turns(session, &log);
            let model = ModelRef::new("p/m");
            log.push(Event::UsageRecorded {
                session,
                message: Some(a2),
                step: None,
                model: model.clone(),
                cost: None,
                purpose: UsagePurpose::Turn,
                tokens: TokenUsage {
                    input: 8_500,
                    ..TokenUsage::default()
                },
            });
            let transcript = MemTranscript(model.clone());
            let summarizer = FakeSummarizer(Some("handoff".into()));
            let proj = log.snap();
            let cx = RewriteCtx {
                window: Some(model_window(10_000, true)),
                token_accounting: TokenAccountingMode::Auto,
                models: Some(&summarizer),
                ..context(session, a2, &model, &proj, &log, &transcript)
            };
            assert!(
                measure(&cx, &proj, cx.window.unwrap(), false)
                    .await
                    .unwrap()
                    > 8_000
            );
            assert!(rewrite_now(cx, &[]).await.unwrap());
            let a3 = MessageId::new();
            log.push(crate::events::started(session, a3, Role::Assistant));
            let after = log.snap();
            let cx = RewriteCtx {
                message: a3,
                projection: &after,
                ..cx
            };
            let p = measure(&cx, &after, cx.window.unwrap(), false)
                .await
                .unwrap();
            assert!(
                p <= 8_000,
                "stale pre-compaction usage floors pressure: {p:?}"
            );
            assert!(recorded_pressure(&after, Some(10_000)).is_none());
        }

        // 2. A cancelled round on the same assistant message cannot revive pre-compaction usage.
        {
            let session = SessionId::new();
            let log = MemLog(Mutex::new(Projection::default()));
            let (_, message) = seed_two_turns(session, &log);
            let model = ModelRef::new("p/m");
            let stream_text = |part| {
                log.push(crate::events::text_start(session, message, part));
                log.push(crate::events::text_delta(
                    session,
                    message,
                    part,
                    "short answer".into(),
                ));
            };
            let record_usage = |input| {
                log.push(Event::UsageRecorded {
                    session,
                    message: Some(message),
                    step: None,
                    model: model.clone(),
                    cost: None,
                    purpose: UsagePurpose::Turn,
                    tokens: TokenUsage {
                        input,
                        ..TokenUsage::default()
                    },
                });
            };
            stream_text(PartId::new());
            record_usage(8_500);
            let (events, _) = staged(
                &log.snap(),
                session,
                message,
                FoldTrigger::Automatic,
                None,
                None,
            );
            for event in events {
                log.push(event);
            }
            let after = log.snap();
            let transcript = MemTranscript(model.clone());
            let cx = RewriteCtx {
                window: Some(model_window(10_000, true)),
                token_accounting: TokenAccountingMode::Provider,
                ..context(session, message, &model, &after, &log, &transcript)
            };
            assert!(recorded_pressure(&after, Some(10_000)).is_none());
            let pressure = measure(&cx, &after, cx.window.unwrap(), false)
                .await
                .unwrap();
            assert!(
                pressure <= 8_000,
                "pre-compaction usage survived: {pressure:?}"
            );

            stream_text(PartId::from_uuid(uuid::Uuid::from_u128(u128::MAX)));
            log.push(crate::events::finished(
                session,
                message,
                Role::Assistant,
                hya_domain::domain::FinishReason::Cancelled,
            ));
            let cancelled = log.snap();
            let pressure = measure(&cx, &cancelled, cx.window.unwrap(), false)
                .await
                .unwrap();
            assert_eq!(
                (
                    recorded_pressure(&cancelled, Some(10_000)).map(|p| p.used),
                    pressure > 8_000
                ),
                (None, false),
                "cancelled round revived stale usage: {pressure:?}"
            );

            record_usage(5_000);
            let after = log.snap();
            let recorded = recorded_pressure(&after, Some(10_000)).unwrap();
            let measured = measure(&cx, &after, cx.window.unwrap(), false)
                .await
                .unwrap();
            assert_eq!(recorded.used, 5_000);
            assert_eq!(measured, recorded.used);
        }
    }

    #[test]
    fn summarizer_preserves_elided_user_constraints_and_tool_evidence() {
        // 1. Mid-message constraint elided from marker is preserved in summarizer prompt & notice.
        {
            let session = SessionId::new();
            let log = MemLog(Mutex::new(Projection::default()));
            let constraint = "Keep the export offline.";
            log.push_user(
                session,
                format!("{}{constraint}{}", "a".repeat(6_000), "z".repeat(6_000)),
            );
            let (_, message) = seed_two_turns(session, &log);
            let proj = log.snap();
            let (prompt, marker) = preview(&proj, session, message);
            assert!(!marker.contains(constraint));
            assert!(CHECKPOINT_NOTICE.contains("User messages may be shortened or omitted"));
            assert!(CHECKPOINT_NOTICE.contains("important user constraints"));
            assert!(prompt.contains("User messages may be shortened or omitted"));
            assert!(prompt.contains("Preserve important user constraints"));
            assert!(prompt.contains(constraint));
        }

        // 2. Summarizer keeps tool evidence alongside a 170k-char user prompt.
        {
            let session = SessionId::new();
            let log = MemLog(Mutex::new(Projection::default()));
            let (_, earlier_assistant) = seed_two_turns(session, &log);
            let part = PartId::new();
            log.push(crate::events::text_start(session, earlier_assistant, part));
            log.push(Event::TextDelta {
                session,
                message: earlier_assistant,
                part,
                delta: "Decision: keep the existing export schema.".into(),
            });
            log.push_user(
                session,
                format!(
                    "Require offline export. {} Never overwrite the original.",
                    "λ".repeat(170_000)
                ),
            );
            let (_, message) = seed_two_turns(session, &log);
            let proj = log.snap();
            let (prompt, _) = preview(&proj, session, message);
            let history = prompt
                .split("</history>")
                .next()
                .unwrap()
                .trim_start_matches("<history>\n")
                .trim();
            assert_eq!(history.matches("[Tool result: read]\nok").count(), 2);
            assert!(history.contains("Decision: keep the existing export schema."));
            assert!(history.contains("Require offline export."));
            assert!(history.contains("Never overwrite the original."));
            assert!(history.chars().count() <= 160_000);
        }
    }

    #[test]
    fn marker_budgets_headers_and_keeps_newest_user_messages() {
        // 1. Header overhead is budgeted across many short user messages.
        {
            let session = SessionId::new();
            let log = MemLog(Mutex::new(Projection::default()));
            for _ in 0..1_999 {
                log.push_user(session, "x".into());
            }
            log.push_user(session, "λ".into());
            let (_, a2) = seed_two_turns(session, &log);
            let proj = log.snap();
            let (_, marker) = preview(&proj, session, a2);
            let body = without_marker_criteria(&marker);
            let section = &body[body.find("\n\nUser messages from").unwrap()..];
            let chars = section.chars().count();

            assert!(chars <= MARKER_USER_CHARS, "rendered {chars} characters");
            assert!(section.contains("earlier user messages omitted"));
            assert!(!section.contains("--- user message 1 ---"));
            assert!(section.contains(
                "--- user message 2000 ---\nλ\n\n--- user message 2001 ---\nfirst request"
            ));
        }

        // 2. Newest user messages are kept while oldest oversized messages are omitted.
        {
            let session = SessionId::new();
            let log = MemLog(Mutex::new(Projection::default()));
            log.push_user(session, format!("oldest {}", "x".repeat(50_000)));
            for i in 0..200 {
                log.push_user(session, format!("{i:03} {}", "y".repeat(1_996)));
            }
            let (_, a2) = seed_two_turns(session, &log);
            let proj = log.snap();
            let (_, marker) = preview(&proj, session, a2);
            let section = &marker[marker.find("User messages from").unwrap()..];
            assert!(section.chars().count() < 49_000, "{}", section.len());
            assert!(section.contains("first request") && section.contains("\n199 "));
            assert!(!section.contains("oldest"));
            assert!(section.contains("earlier user messages omitted"));
        }
    }

    struct CountingTranscript(MemTranscript, std::sync::atomic::AtomicUsize);
    impl crate::tool::rewrite::Transcript for CountingTranscript {
        fn messages<'a>(
            &'a self,
            p: &'a Projection,
        ) -> BoxFuture<'a, Result<Vec<Message>, ToolError>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.messages(p)
        }
    }

    struct StatusRewriter;
    impl Rewriter for StatusRewriter {
        fn before_round<'a>(
            &'a self,
            cx: RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, ToolError>> {
            Box::pin(async move {
                let status = Event::Extension {
                    session: cx.session,
                    bundle: "hya/compaction".into(),
                    kind: "context_status".into(),
                    payload: json!({"tokens": 1}),
                };
                cx.log.append(cx.session, vec![status]).await?;
                Ok(true)
            })
        }
        fn rewrite_now<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
            self.before_round(cx)
        }
    }

    #[tokio::test]
    async fn an_extension_state_only_rewrite_does_not_rerender_the_transcript() {
        let session = SessionId::new();
        let log = MemLog(Mutex::new(Projection::default()));
        let (_, a2) = seed_two_turns(session, &log);
        let model = ModelRef::new("p/m");
        let transcript = CountingTranscript(MemTranscript(model.clone()), Default::default());
        let proj = log.snap();
        let mut cache = RenderedTranscriptCache::default();
        cache.update(
            &AgentName::new(super::super::AGENT),
            &proj,
            &model,
            &Default::default(),
            None,
        );
        let cx = RewriteCtx {
            window: Some(model_window(100_000, false)),
            ..context(session, a2, &model, &proj, &log, &transcript)
        };
        let exts: [Arc<dyn Rewriter>; 1] = [Arc::new(StatusRewriter)];
        assert!(before_round_cached(cx, &exts, &cache).await.unwrap());
        assert_eq!(transcript.1.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
