//! The rewrite primitive: remove everything before the current step.

use std::sync::Arc;

use hya_native_v3_wire::domain::context::{COMPACT_CONTEXT_MARKER, marker_criteria};
use hya_native_v3_wire::domain::context_tokens::{TokenAccounting, TokenAccountingMode};
use hya_native_v3_wire::domain::{
    CompactionStrategy, Event, MessageId, Projection, Role, SessionId, StepCut, TodoItem,
};
use hya_tool::rewrite::{Pressure, RewriteCtx, Rewriter, ToolError};

use super::request::{collect_text, compacted_messages, is_marker};
use super::round::system_message_events;
use crate::error::CoreError;

pub(crate) mod token_cache;

/// Share of `max_context` (percent) the request may fill before the context
/// is reduced.
const TRIGGER_PERCENT: u64 = 80;

/// Share of `max_context` (percent) at which the model is asked, once per
/// turn, to bring its todo list up to date before a rewrite.
const CRITERIA_CHECKPOINT_PERCENT: u64 = 60;

/// Prefix of the goal-checkpoint notice; marks it in the transcript.
pub(super) const CRITERIA_CHECKPOINT: &str = "[hya] Goal checkpoint:";

pub(super) fn is_criteria_checkpoint(
    message: &hya_native_v3_wire::domain::MessageProjection,
) -> bool {
    message.role == Role::System && collect_text(&message.parts).starts_with(CRITERIA_CHECKPOINT)
}

/// Who started a rewrite.
#[derive(Clone, Copy, Debug)]
pub(super) enum Initiator {
    /// The model, through the `rewrite` tool, from inside the current step.
    Model,
    /// The harness, before the next step starts.
    Harness,
}

/// Reduce the Context before a round, in bare and full mode: each extension
/// in order with the request's [`Pressure`], then, while the request is still
/// over the threshold, the kernel's own Rewrite. When nothing changed, the
/// goal checkpoint. `true` when the log changed.
///
/// Over the threshold, `compaction.before` runs once before any reduction and
/// `compaction.after` runs once after reduction finishes (whether handled by an
/// extension, by the kernel's Rewrite, or when nothing was removable).
///
/// An extension that changed the log makes the recorded usage stale, so the
/// request is estimated again from the re-read projection.
pub async fn before_round(
    cx: RewriteCtx<'_>,
    extensions: &[Arc<dyn Rewriter>],
) -> Result<bool, ToolError> {
    before_round_impl(cx, extensions, None).await
}

/// Reduce context using the rendered messages of `cx.projection` and the
/// turn's memoized part estimates. Re-render if an extension changes the log.
pub async fn before_round_cached(
    cx: RewriteCtx<'_>,
    extensions: &[Arc<dyn Rewriter>],
    transcript: &super::request::RenderedTranscriptCache,
) -> Result<bool, ToolError> {
    before_round_impl(cx, extensions, Some(transcript)).await
}

async fn before_round_impl(
    cx: RewriteCtx<'_>,
    extensions: &[Arc<dyn Rewriter>],
    transcript: Option<&super::request::RenderedTranscriptCache>,
) -> Result<bool, ToolError> {
    let mut pressure = measure(&cx, cx.projection, false, transcript).await?;
    let fired_before =
        if let (Some(hooks), Some(pressure)) = (cx.hooks, pressure.filter(|p| p.over())) {
            hooks
                .before(
                    cx.session,
                    usize::try_from(pressure.used).unwrap_or(usize::MAX),
                )
                .await;
            true
        } else {
            false
        };
    let mut reread: Option<Arc<Projection>> = None;
    for extension in extensions {
        let projection = reread.as_deref().unwrap_or(cx.projection);
        let changed = extension
            .before_round(RewriteCtx {
                projection,
                pressure,
                hooks: None,
                ..cx
            })
            .await?;
        if changed {
            let projection = cx.log.projection(cx.session).await?;
            pressure = measure(&cx, &projection, true, None).await?;
            reread = Some(projection);
        }
    }
    let projection = reread.as_deref().unwrap_or(cx.projection);
    let kernel_marker_tokens = if let Some(pressure) = pressure.filter(|pressure| pressure.over()) {
        commit(&cx, projection, Some(pressure)).await?
    } else {
        None
    };
    if fired_before && let Some(hooks) = cx.hooks {
        let summary_tokens = kernel_marker_tokens.unwrap_or_else(|| {
            reread
                .as_deref()
                .map_or(0, |after| new_marker_tokens(cx.projection, after))
        });
        hooks.after(cx.session, summary_tokens).await;
    }
    if kernel_marker_tokens.is_some() || reread.is_some() {
        return Ok(true);
    }
    criteria_checkpoint(&cx, pressure).await
}

/// Reduce the Context now (`/summarize`): the first extension whose
/// `rewrite_now` changes the log ends it; otherwise the kernel's own Rewrite.
/// `true` when the log changed.
///
/// Fires `compaction.before` and `compaction.after` in a balanced 1:1 pair.
///
/// A reduction on request has no threshold: the pressure carries `0`, which
/// is how the log marks a manual reduction.
pub async fn rewrite_now(
    cx: RewriteCtx<'_>,
    extensions: &[Arc<dyn Rewriter>],
) -> Result<bool, ToolError> {
    let pressure = measure(&cx, cx.projection, false, None)
        .await?
        .map(|pressure| Pressure {
            threshold: 0,
            ..pressure
        });
    if let Some(hooks) = cx.hooks {
        let used = pressure.map_or(0, |p| usize::try_from(p.used).unwrap_or(usize::MAX));
        hooks.before(cx.session, used).await;
    }
    let ext_cx = RewriteCtx {
        pressure,
        hooks: None,
        ..cx
    };
    let mut changed = false;
    let mut summary_tokens = 0usize;
    for extension in extensions {
        if extension.rewrite_now(ext_cx).await? {
            changed = true;
            if let Ok(after) = cx.log.projection(cx.session).await {
                summary_tokens = new_marker_tokens(cx.projection, &after);
            }
            break;
        }
    }
    if !changed && let Some(marker_tokens) = commit(&cx, cx.projection, pressure).await? {
        changed = true;
        summary_tokens = marker_tokens;
    }
    if let Some(hooks) = cx.hooks {
        hooks.after(cx.session, summary_tokens).await;
    }
    Ok(changed)
}

/// Estimated tokens of a compaction marker added between `before` and `after`,
/// or `0` when no new marker was committed (for example, eviction-only shake).
fn new_marker_tokens(before: &Projection, after: &Projection) -> usize {
    let before_marker = compacted_messages(before)
        .first()
        .filter(|row| is_marker(row))
        .map(|row| row.id);
    let Some(after_marker) = compacted_messages(after)
        .first()
        .filter(|row| is_marker(row))
    else {
        return 0;
    };
    if before_marker == Some(after_marker.id) {
        return 0;
    }
    collect_text(&after_marker.parts).len() / 4
}

/// The size of the request `projection` yields against the threshold, honoring
/// `cx.token_accounting`. Once a reduction made the recorded usage `stale`, the
/// local estimate alone. `None` without a window.
async fn measure(
    cx: &RewriteCtx<'_>,
    projection: &Projection,
    stale: bool,
    transcript: Option<&super::request::RenderedTranscriptCache>,
) -> Result<Option<Pressure>, ToolError> {
    let Some(window) = cx.window.filter(|window| window.max_context > 0) else {
        return Ok(None);
    };
    let tokens = if let Some(tokens) =
        transcript.and_then(|cache| cache.token_totals().pressure(window, cx.token_accounting))
    {
        tokens
    } else {
        let rendered;
        let messages = if let Some(transcript) = transcript {
            transcript.messages()
        } else {
            rendered = cx.transcript.messages(projection).await?;
            &rendered
        };
        token_cache::uncached_tokens(
            &TokenAccounting::new(cx.token_accounting).with_tool_images(window.sends_tool_images),
            messages,
            window,
            stale,
        )
    };
    let mut used = tokens.saturating_add(cx.overhead_tokens) as u64;
    if !stale
        && cx.token_accounting != TokenAccountingMode::Estimate
        && let Some(last) = last_round(projection)
    {
        used = used.max(last);
    }
    Ok(Some(Pressure {
        used,
        threshold: threshold(window.max_context),
    }))
}

/// The kernel's own Rewrite of `projection` before the next step: the
/// marker's estimated tokens, or `None` when nothing was removable.
async fn commit(
    cx: &RewriteCtx<'_>,
    projection: &Projection,
    pressure: Option<Pressure>,
) -> Result<Option<usize>, ToolError> {
    let rewrite = rewrite_events(
        projection,
        cx.session,
        cx.message,
        Initiator::Harness,
        pressure,
    )
    .map_err(|error| ToolError::Other(error.to_string()))?;
    let Some((events, _)) = rewrite else {
        return Ok(None);
    };
    let marker_tokens = events
        .iter()
        .find_map(|event| match event {
            Event::TextDelta { delta, .. } => Some(delta.len() / 4),
            _ => None,
        })
        .unwrap_or_default();
    cx.log.append(cx.session, events).await?;
    Ok(Some(marker_tokens))
}

/// Ask the model, at most once per turn, to record the task's completion
/// criteria and their status in its todo list, when the request would fill
/// [`CRITERIA_CHECKPOINT_PERCENT`] of the window by `pressure`. The notice is a
/// system message in the log, so the request stays a function of the View.
/// Returns whether it was appended.
async fn criteria_checkpoint(
    cx: &RewriteCtx<'_>,
    pressure: Option<Pressure>,
) -> Result<bool, ToolError> {
    let (Some(pressure), Some(window)) = (pressure, cx.window) else {
        return Ok(false);
    };
    if pressure.used * 100 < u64::from(window.max_context) * CRITERIA_CHECKPOINT_PERCENT {
        return Ok(false);
    }
    let projection = cx.projection;
    let visible = compacted_messages(projection);
    if visible
        .first()
        .is_some_and(|row| is_marker(row) && row.id > cx.message)
        || projection
            .session
            .messages
            .iter()
            .rev()
            .take_while(|row| row.id != cx.message)
            .any(is_criteria_checkpoint)
    {
        return Ok(false);
    }
    let text = format!(
        "{CRITERIA_CHECKPOINT} earlier context will soon be removed; only the user messages and your todo list are kept verbatim. Record in the todo list every result you have derived and still need (values, findings, decisions), then continue the task. Anything not in the list will have to be worked out again."
    );
    cx.log
        .append(
            cx.session,
            system_message_events(cx.session, MessageId::new(), text),
        )
        .await?;
    Ok(true)
}

/// The rewrite threshold of a `max_context` window.
fn threshold(max_context: u32) -> u64 {
    u64::from(max_context) * TRIGGER_PERCENT / 100
}

/// The latest recorded round's `prompt + output` tokens.
fn last_round(projection: &Projection) -> Option<u64> {
    let last = projection
        .session
        .messages
        .iter()
        .rev()
        .filter(|message| message.role == Role::Assistant)
        .find_map(|message| message.usage.as_ref())?
        .last_round;
    Some(last.prompt().saturating_add(last.output))
}

/// The last recorded round against the threshold, which a model-initiated
/// rewrite records; `None` without usage or a window.
pub(super) fn recorded_pressure(
    projection: &Projection,
    max_context: Option<u32>,
) -> Option<Pressure> {
    let window = max_context.filter(|window| *window > 0)?;
    Some(Pressure {
        used: last_round(projection)?,
        threshold: threshold(window),
    })
}

/// Remove everything before the current step of `message`: the visible
/// messages before the turn's user message, and the earlier steps of
/// `message`. Keeps the turn's user message and the current step.
///
/// The batch to append: a system marker that repeats every earlier user
/// message verbatim, then `ContextCompacted{strategy: Rewrite}`. Returns it
/// with the folded message count, or `None` when nothing is removable.
pub(super) fn rewrite_events(
    projection: &Projection,
    session: SessionId,
    message: MessageId,
    initiator: Initiator,
    pressure: Option<Pressure>,
) -> Result<Option<(Vec<Event>, u32)>, CoreError> {
    let visible = compacted_messages(projection);
    let at = visible
        .iter()
        .position(|row| row.id == message)
        .ok_or_else(|| {
            CoreError::Invalid(format!(
                "rewrite: message {message} is not in the live context"
            ))
        })?;
    let current = &visible[at];
    // The turn's head: its user message, or the message itself without one.
    let head = visible[..at]
        .iter()
        .rposition(|row| row.role == Role::User)
        .unwrap_or(at);
    let step_start = match initiator {
        Initiator::Model => current.last_step_start.unwrap_or(0),
        Initiator::Harness => current.parts.len(),
    };
    let earlier_parts = current
        .parts
        .get(current.folded_parts..step_start)
        .unwrap_or(&[]);
    // An earlier marker is the record of a past rewrite, not content.
    let earlier_messages = visible[..head].iter().filter(|row| !is_marker(row)).count();
    if earlier_messages == 0 && earlier_parts.is_empty() {
        return Ok(None);
    }
    let kept_head = visible[head].id;
    let step_cut = earlier_parts.last().map(|part| StepCut {
        through_part: part.id(),
        kept_head,
    });
    let to_message = match step_cut {
        Some(_) => message,
        // `earlier_messages > 0` here, so the head has a message before it.
        None => visible[head - 1].id,
    };
    let from_message = if head > 0 { visible[0].id } else { message };
    let folded_count = u32::try_from(head + usize::from(step_cut.is_some())).unwrap_or(u32::MAX);
    let users: Vec<String> = projection
        .session
        .messages
        .iter()
        .take_while(|row| row.id != kept_head)
        .filter(|row| row.role == Role::User)
        .map(|row| collect_text(&row.parts))
        .collect();
    let (input_tokens_est, threshold) =
        pressure.map_or((0, 0), |pressure| (pressure.used, pressure.threshold));
    let marker = MessageId::new();
    let todos = projection.session.todos.as_deref().unwrap_or_default();
    let mut events = system_message_events(session, marker, marker_text(initiator, &users, todos));
    events.push(Event::ContextCompacted {
        session,
        message: marker,
        strategy: CompactionStrategy::Rewrite,
        from_message,
        to_message,
        folded_count,
        input_tokens_est,
        threshold,
        step_cut,
    });
    Ok(Some((events, folded_count)))
}

fn marker_text(initiator: Initiator, users: &[String], todos: &[TodoItem]) -> String {
    let by = match initiator {
        Initiator::Model => "model",
        Initiator::Harness => "harness",
    };
    let users: Vec<String> = users
        .iter()
        .enumerate()
        .map(|(n, text)| format!("--- user message {} ---\n{text}", n + 1))
        .collect();
    let mut marker = format!(
        "{COMPACT_CONTEXT_MARKER}[hya] Earlier context was removed by the {by}. It stays in the session log and cannot be read back.\nUser messages from the removed part, verbatim:\n\n{}",
        users.join("\n\n")
    );
    marker.push_str("\n\n");
    marker.push_str(&marker_criteria(todos));
    marker
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use futures::future::BoxFuture;
    use hya_native_v3_wire::domain::context::{COMPACT_CONTEXT_MARKER, ReasoningReplayPolicy};
    use hya_native_v3_wire::domain::context_tokens::TokenAccountingMode;
    use hya_native_v3_wire::domain::{
        AgentName, Envelope, Event, EventSeq, FinishReason, Message, MessageId, ModelRef, PartId,
        Projection, Role, SessionId, TokenUsage, UsagePurpose,
    };
    use hya_tool::rewrite::{
        CompactionHooks, ModelWindow, RewriteCtx, Rewriter, SessionLog, Transcript,
    };

    use super::{before_round, rewrite_now};
    use crate::kernel::request::{AttachmentData, projection_to_messages};
    use crate::kernel::round::system_message_events;

    struct MemLog {
        projection: Mutex<Projection>,
    }

    impl MemLog {
        fn from_events(events: Vec<Event>) -> Self {
            let mut proj = Projection::default();
            for (idx, event) in events.into_iter().enumerate() {
                proj.apply(&Envelope {
                    seq: EventSeq((idx + 1) as u64),
                    ts_millis: 0,
                    event,
                });
            }
            Self {
                projection: Mutex::new(proj),
            }
        }

        fn snapshot(&self) -> Arc<Projection> {
            Arc::new(self.projection.lock().unwrap().clone())
        }
    }

    impl SessionLog for MemLog {
        fn projection<'a>(
            &'a self,
            _session: SessionId,
        ) -> BoxFuture<'a, Result<Arc<Projection>, hya_tool::rewrite::ToolError>> {
            Box::pin(async move { Ok(self.snapshot()) })
        }

        fn append<'a>(
            &'a self,
            _session: SessionId,
            events: Vec<Event>,
        ) -> BoxFuture<'a, Result<(), hya_tool::rewrite::ToolError>> {
            Box::pin(async move {
                let mut proj = self.projection.lock().unwrap();
                for event in events {
                    let seq = EventSeq(proj.last_seq + 1);
                    proj.apply(&Envelope {
                        seq,
                        ts_millis: 0,
                        event,
                    });
                }
                Ok(())
            })
        }
    }

    struct SimpleTranscript(ModelRef);

    impl Transcript for SimpleTranscript {
        fn messages<'a>(
            &'a self,
            projection: &'a Projection,
        ) -> BoxFuture<'a, Result<Vec<Message>, hya_tool::rewrite::ToolError>> {
            Box::pin(async move {
                Ok(projection_to_messages(
                    &AgentName::new("hya-bare"),
                    projection,
                    &self.0,
                    &AttachmentData::new(),
                ))
            })
        }
    }

    #[derive(Default)]
    struct RecordingHooks {
        before: Mutex<Vec<usize>>,
        after: Mutex<Vec<usize>>,
    }

    impl CompactionHooks for RecordingHooks {
        fn before<'a>(&'a self, _session: SessionId, tokens: usize) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.before.lock().unwrap().push(tokens);
            })
        }

        fn after<'a>(&'a self, _session: SessionId, summary_tokens: usize) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.after.lock().unwrap().push(summary_tokens);
            })
        }
    }

    fn seed_two_turn_log(
        session: SessionId,
        model: &ModelRef,
        assistant_body: &str,
        reported_input: u64,
    ) -> (MemLog, MessageId) {
        let u1 = MessageId::new();
        let u1p = PartId::new();
        let a1 = MessageId::new();
        let a1p = PartId::new();
        let u2 = MessageId::new();
        let u2p = PartId::new();
        let a2 = MessageId::new();
        let mut events = vec![
            Event::MessageStarted {
                session,
                message: u1,
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message: u1,
                part: u1p,
            },
            Event::TextDelta {
                session,
                message: u1,
                part: u1p,
                delta: "first prompt".into(),
            },
            Event::MessageFinished {
                session,
                message: u1,
                role: Role::User,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
            Event::MessageStarted {
                session,
                message: a1,
                role: Role::Assistant,
                agent: None,
                model: Some(model.clone()),
            },
            Event::TextStart {
                session,
                message: a1,
                part: a1p,
            },
            Event::TextDelta {
                session,
                message: a1,
                part: a1p,
                delta: assistant_body.into(),
            },
            Event::MessageFinished {
                session,
                message: a1,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ];
        if reported_input > 0 {
            events.push(Event::UsageRecorded {
                session,
                message: Some(a1),
                step: None,
                model: model.clone(),
                purpose: UsagePurpose::Turn,
                tokens: TokenUsage {
                    input: reported_input,
                    output: 20,
                    ..TokenUsage::default()
                },
            });
        }
        events.extend([
            Event::MessageStarted {
                session,
                message: u2,
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message: u2,
                part: u2p,
            },
            Event::TextDelta {
                session,
                message: u2,
                part: u2p,
                delta: "second prompt".into(),
            },
            Event::MessageFinished {
                session,
                message: u2,
                role: Role::User,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
            Event::MessageStarted {
                session,
                message: a2,
                role: Role::Assistant,
                agent: None,
                model: Some(model.clone()),
            },
        ]);
        (MemLog::from_events(events), a2)
    }

    #[tokio::test]
    async fn before_round_honors_estimate_token_accounting_mode() {
        let session = SessionId::new();
        let model = ModelRef::new("fake/model");
        let transcript = SimpleTranscript(model.clone());
        let window = Some(ModelWindow {
            max_context: 4_000,
            usage_reporting: true,
            reasoning_replay: ReasoningReplayPolicy::None,
            sends_tool_images: false,
        });

        // Short text (~20 tokens), but provider reports 3,600 (> 80% of 4,000 = 3,200).
        // Under `Estimate`, provider usage is ignored -> no rewrite fires.
        let (est_log, est_msg) = seed_two_turn_log(session, &model, "tiny answer", 3_600);
        let est_proj = est_log.snapshot();
        let est_changed = before_round(
            RewriteCtx {
                session,
                message: est_msg,
                model: &model,
                projection: &est_proj,
                window,
                overhead_tokens: 0,
                pressure: None,
                workdir: Path::new("."),
                token_accounting: TokenAccountingMode::Estimate,
                log: &est_log,
                transcript: &transcript,
                models: None,
                hooks: None,
            },
            &[],
        )
        .await
        .unwrap();
        assert!(
            !est_changed,
            "Estimate mode must ignore inflated provider usage and skip 80% rewrite"
        );

        // Under `Auto`, the same projection triggers the 80% auto-rewrite.
        let (auto_log, auto_msg) = seed_two_turn_log(session, &model, "tiny answer", 3_600);
        let auto_proj = auto_log.snapshot();
        let auto_changed = before_round(
            RewriteCtx {
                session,
                message: auto_msg,
                model: &model,
                projection: &auto_proj,
                window,
                overhead_tokens: 0,
                pressure: None,
                workdir: Path::new("."),
                token_accounting: TokenAccountingMode::Auto,
                log: &auto_log,
                transcript: &transcript,
                models: None,
                hooks: None,
            },
            &[],
        )
        .await
        .unwrap();
        assert!(
            auto_changed,
            "Auto mode must still trigger 80% rewrite on reported usage"
        );
    }

    struct StubRewriter {
        /// Whether `before_round` appends a note (simulating shake/remote).
        change_in_before: bool,
        /// Whether `before_round` folds the history below threshold.
        fold_in_before: bool,
        /// Whether `rewrite_now` handles `/summarize`.
        handle_now: bool,
    }

    impl Rewriter for StubRewriter {
        fn before_round<'a>(
            &'a self,
            cx: RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, hya_tool::rewrite::ToolError>> {
            Box::pin(async move {
                assert!(
                    cx.hooks.is_none(),
                    "kernel owns compaction.before/after; extensions receive hooks: None"
                );
                if !self.change_in_before {
                    return Ok(false);
                }
                if self.fold_in_before {
                    let marker = MessageId::new();
                    let mut events = system_message_events(
                        cx.session,
                        marker,
                        format!("{COMPACT_CONTEXT_MARKER}short summary"),
                    );
                    events.push(Event::ContextCompacted {
                        session: cx.session,
                        message: marker,
                        strategy: hya_native_v3_wire::domain::CompactionStrategy::Native,
                        from_message: cx.projection.session.messages[0].id,
                        to_message: cx.projection.session.messages[1].id,
                        folded_count: 2,
                        input_tokens_est: 0,
                        threshold: 0,
                        step_cut: None,
                    });
                    cx.log.append(cx.session, events).await?;
                } else {
                    // Append a non-compacting extension event (like shake or oversized remote).
                    cx.log
                        .append(
                            cx.session,
                            vec![Event::Extension {
                                session: cx.session,
                                bundle: "test/stub".into(),
                                kind: "shook".into(),
                                payload: serde_json::json!({}),
                            }],
                        )
                        .await?;
                }
                Ok(true)
            })
        }

        fn rewrite_now<'a>(
            &'a self,
            cx: RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, hya_tool::rewrite::ToolError>> {
            Box::pin(async move {
                assert!(cx.hooks.is_none());
                if !self.handle_now {
                    return Ok(false);
                }
                let marker = MessageId::new();
                let mut events = system_message_events(
                    cx.session,
                    marker,
                    format!("{COMPACT_CONTEXT_MARKER}manual summary body"),
                );
                events.push(Event::ContextCompacted {
                    session: cx.session,
                    message: marker,
                    strategy: hya_native_v3_wire::domain::CompactionStrategy::Native,
                    from_message: cx.projection.session.messages[0].id,
                    to_message: cx.projection.session.messages[1].id,
                    folded_count: 2,
                    input_tokens_est: 0,
                    threshold: 0,
                    step_cut: None,
                });
                cx.log.append(cx.session, events).await?;
                Ok(true)
            })
        }
    }

    #[tokio::test]
    async fn compaction_hooks_stay_one_to_one_across_shake_remote_commit_and_summarize() {
        let session = SessionId::new();
        let model = ModelRef::new("fake/model");
        let transcript = SimpleTranscript(model.clone());
        let window = Some(ModelWindow {
            max_context: 4_000,
            usage_reporting: true,
            reasoning_replay: ReasoningReplayPolicy::None,
            sends_tool_images: false,
        });

        // 1. Shake-only drops below threshold (stale re-estimate of tiny text << 3200).
        let (log, msg) = seed_two_turn_log(session, &model, "tiny", 3_600);
        let proj = log.snapshot();
        let hooks = RecordingHooks::default();
        let ext: Arc<dyn Rewriter> = Arc::new(StubRewriter {
            change_in_before: true,
            fold_in_before: false,
            handle_now: false,
        });
        let changed = before_round(
            RewriteCtx {
                session,
                message: msg,
                model: &model,
                projection: &proj,
                window,
                overhead_tokens: 0,
                pressure: None,
                workdir: Path::new("."),
                token_accounting: TokenAccountingMode::Auto,
                log: &log,
                transcript: &transcript,
                models: None,
                hooks: Some(&hooks),
            },
            std::slice::from_ref(&ext),
        )
        .await
        .unwrap();
        assert!(changed);
        assert_eq!(hooks.before.lock().unwrap().len(), 1);
        assert_eq!(hooks.after.lock().unwrap().len(), 1);

        // 2. Remote/extension runs AND pressure stays over threshold -> falls through to kernel commit.
        // Must fire before ONCE and after ONCE (never double after!).
        let huge = "earlier detail ".repeat(4_000);
        let (log, msg) = seed_two_turn_log(session, &model, &huge, 0);
        let proj = log.snapshot();
        let hooks = RecordingHooks::default();
        let ext: Arc<dyn Rewriter> = Arc::new(StubRewriter {
            change_in_before: true,
            fold_in_before: false,
            handle_now: false,
        });
        let changed = before_round(
            RewriteCtx {
                session,
                message: msg,
                model: &model,
                projection: &proj,
                window,
                overhead_tokens: 0,
                pressure: None,
                workdir: Path::new("."),
                token_accounting: TokenAccountingMode::Auto,
                log: &log,
                transcript: &transcript,
                models: None,
                hooks: Some(&hooks),
            },
            std::slice::from_ref(&ext),
        )
        .await
        .unwrap();
        assert!(changed);
        assert_eq!(hooks.before.lock().unwrap().len(), 1);
        assert_eq!(hooks.after.lock().unwrap().len(), 1);
        assert!(hooks.after.lock().unwrap()[0] > 0);

        // 3. `/summarize` (`rewrite_now`) via extension AND via kernel fallback both fire 1:1 hooks.
        for handle_now in [true, false] {
            let (log, msg) = seed_two_turn_log(session, &model, "body", 0);
            let proj = log.snapshot();
            let hooks = RecordingHooks::default();
            let ext: Arc<dyn Rewriter> = Arc::new(StubRewriter {
                change_in_before: false,
                fold_in_before: false,
                handle_now,
            });
            let changed = rewrite_now(
                RewriteCtx {
                    session,
                    message: msg,
                    model: &model,
                    projection: &proj,
                    window,
                    overhead_tokens: 0,
                    pressure: None,
                    workdir: Path::new("."),
                    token_accounting: TokenAccountingMode::Auto,
                    log: &log,
                    transcript: &transcript,
                    models: None,
                    hooks: Some(&hooks),
                },
                std::slice::from_ref(&ext),
            )
            .await
            .unwrap();
            assert!(changed, "handle_now={handle_now}");
            assert_eq!(
                hooks.before.lock().unwrap().len(),
                1,
                "handle_now={handle_now}"
            );
            assert_eq!(
                hooks.after.lock().unwrap().len(),
                1,
                "handle_now={handle_now}"
            );
            assert!(
                hooks.after.lock().unwrap()[0] > 0,
                "handle_now={handle_now}"
            );
        }
    }
}
