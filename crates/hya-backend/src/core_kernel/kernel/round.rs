//! One model round: drain a provider stream into durable events.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use crate::provider::{EventStream, ProviderError, router::BatchEventStream};
use crate::tool::deadline::{RunDeadline, Stage};
use futures::{FutureExt, StreamExt};
use hya_native_v3_wire::domain::{
    Event, FinishReason, MessageId, ModelRef, PartId, Role, SessionId, TokenUsage, ToolCallId,
    UsagePurpose,
};
use tokio::time::{Instant, Sleep};
use tokio_util::sync::CancellationToken;

use super::Emit;
use crate::core_kernel::error::CoreError;
use futures::future::BoxFuture;

/// A tool call the model requested in a round.
pub struct ToolCall {
    /// Part that carries the call.
    pub part: PartId,
    /// Provider call id the result pairs with.
    pub call: ToolCallId,
    /// Requested tool name.
    pub name: String,
    /// Arguments as the model sent them.
    pub input: serde_json::Value,
    /// Raw argument text from the provider's live deltas when available.
    pub raw_input: Option<std::sync::Arc<str>>,
}

impl ToolCall {
    /// Pair a successful outcome with the call that produced it.
    #[must_use]
    pub fn result_event(
        &self,
        session: SessionId,
        message: MessageId,
        output: serde_json::Value,
        time_ms: u64,
    ) -> Event {
        Event::ToolResult {
            session,
            message,
            part: self.part,
            call: self.call,
            output,
            time_ms,
            authorization: None,
        }
    }

    /// Pair a failed outcome with this call, including any structured error supplied by the host.
    #[must_use]
    pub fn error_event(
        &self,
        session: SessionId,
        message: MessageId,
        message_text: String,
        value: Option<serde_json::Value>,
    ) -> Event {
        Event::ToolError {
            session,
            message,
            part: self.part,
            call: self.call,
            message_text,
            value,
            authorization: None,
        }
    }
}

/// What a completed round asks for next.
pub struct Round {
    /// Calls to run, in stream order.
    pub tool_calls: Vec<ToolCall>,
    /// Why the stream ended.
    pub finish: FinishReason,
    /// Usage the provider reported for the round.
    pub tokens: Option<TokenUsage>,
    /// The stream showed only reasoning until a run-deadline stage, so it
    /// was stopped there (docs/kernel.md).
    pub deadline_cut: Option<DeadlineCut>,
}

/// A reasoning-only stream stopped at a run-deadline stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadlineCut {
    /// The newly reached stage.
    pub stage: Stage,
    /// The reasoning the step streamed before the cut.
    pub reasoning: String,
}

/// A round that failed, with whether the model had already produced output.
pub struct Failure {
    /// Why the round failed.
    pub error: CoreError,
    /// The stream opened and the step was started in the log.
    pub step_started: bool,
    /// The model had requested a tool call.
    pub saw_tool_call: bool,
    /// The round had streamed nonempty assistant text.
    pub saw_text: bool,
}

/// Replaces a completed text part before it is persisted (the full mode's
/// `text.complete` hook).
pub trait CompleteText: Send + Sync {
    /// The replacement for `text`, or `None` to keep it.
    fn complete<'a>(
        &'a self,
        session: SessionId,
        message: MessageId,
        part: PartId,
        text: String,
    ) -> BoxFuture<'a, Option<String>>;
}

#[derive(Default)]
struct Open(Vec<(PartId, String)>);

impl Open {
    fn append(&mut self, part: PartId, delta: &str) {
        if let Some((_, body)) = self.0.iter_mut().find(|(id, _)| *id == part) {
            body.push_str(delta);
        }
    }

    fn take(&mut self, part: PartId) -> Option<String> {
        let at = self.0.iter().position(|(id, _)| *id == part)?;
        Some(self.0.remove(at).1)
    }
}

/// Build the complete round from canonical provider events.
#[derive(Default)]
struct CompleteBuilder {
    tool_calls: Vec<ToolCall>,
    // Parts still streaming, in stream order.
    text: Open,
    reasoning: Open,
    tool_input: std::collections::HashMap<PartId, String>,
    // Reasoning parts already ended, in stream order.
    reasoned: Vec<String>,
    // Ended reasoning parts that carry data a route replays.
    replayable: Vec<PartId>,
    finish: Option<FinishReason>,
    tokens: Option<TokenUsage>,
    saw_text: bool,
    saw_text_part: bool,
    saw_tool_start: bool,
    saw_reasoning: bool,
    deadline_cut: Option<DeadlineCut>,
}

/// Drain `stream`, then record the round's usage as `UsageRecorded`, also
/// when the stream failed after reporting it (that round was billed).
/// Recording on the failure path is best-effort and never masks the round's
/// own error.
#[allow(clippy::too_many_arguments)]
pub async fn collect(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    session: SessionId,
    message: MessageId,
    step: u32,
    model: &ModelRef,
    stream: EventStream,
    cancel: &CancellationToken,
) -> Result<Round, Failure> {
    collect_batches(
        emit,
        complete,
        session,
        message,
        step,
        model,
        Box::pin(stream.map(|item| item.map(|event| vec![event]))),
        cancel,
    )
    .await
}

/// Collect canonical events in provider read order, polling once per read batch.
/// Flush live deltas for a part before replacing or completing it, and
/// flush all remaining deltas before persisting open parts. The emitter
/// timestamps the resulting live frames.
#[allow(clippy::too_many_arguments)]
pub async fn collect_batches(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    session: SessionId,
    message: MessageId,
    step: u32,
    model: &ModelRef,
    stream: BatchEventStream,
    cancel: &CancellationToken,
) -> Result<Round, Failure> {
    let mut drained = CompleteBuilder::default();
    let mut result = drain(
        emit,
        complete,
        session,
        message,
        stream,
        &mut drained,
        cancel,
    )
    .await;
    if let Some(usage) = drained.tokens.filter(|usage| !usage.is_zero()) {
        let record = emit
            .emit(
                session,
                vec![Event::UsageRecorded {
                    session,
                    message: Some(message),
                    step: Some(step),
                    model: model.clone(),
                    purpose: UsagePurpose::Turn,
                    tokens: usage,
                }],
            )
            .await;
        match (&result, record) {
            (Ok(()), Err(error)) => result = Err(error),
            (Err(_), Err(error)) => {
                tracing::warn!(%session, "usage record for a failed round was not appended: {error:#}");
            }
            (_, Ok(())) => {}
        }
    }
    match result {
        Ok(()) => Ok(Round {
            tool_calls: drained.tool_calls,
            finish: drained.finish.unwrap_or(FinishReason::Stop),
            tokens: drained.tokens,
            deadline_cut: drained.deadline_cut,
        }),
        Err(error) => Err(Failure {
            error,
            step_started: true,
            saw_tool_call: !drained.tool_calls.is_empty(),
            saw_text: drained.saw_text,
        }),
    }
}

const LIVE_DELTA_INTERVAL: Duration = Duration::from_millis(17);

#[derive(Default)]
struct LiveDeltas {
    next_emit_at: Option<Instant>,
    pending: VecDeque<(PartId, Event)>,
    sleep: Option<Pin<Box<Sleep>>>,
}

impl LiveDeltas {
    fn push(&mut self, emit: &dyn Emit, mut event: Event) {
        let (part, delta) = Self::fields(&mut event);
        if delta.is_empty() {
            return;
        }
        if let Some((_, buffered)) = self.pending.iter_mut().find(|(id, _)| *id == part) {
            Self::fields(buffered).1.push_str(delta);
            return;
        }
        self.pending.push_back((part, event));
        if self.pending.len() == 1 {
            match self.next_emit_at {
                Some(at) if Instant::now() < at => self.arm(at),
                _ => self.emit_next(emit),
            }
        }
    }

    fn fields(event: &mut Event) -> (PartId, &mut String) {
        match event {
            Event::TextDelta { part, delta, .. }
            | Event::ReasoningDelta { part, delta, .. }
            | Event::ToolInputDelta { part, delta, .. } => (*part, delta),
            _ => unreachable!("expected a live delta"),
        }
    }

    fn emit_next(&mut self, emit: &dyn Emit) {
        if let Some((_, event)) = self.pending.pop_front() {
            self.publish(emit, event);
        }
    }

    // A tool request carries its complete input, so flushes drop pending input
    // fragments instead of publishing one frame per call outside the pacing.
    fn flush_part(&mut self, emit: &dyn Emit, part: PartId) {
        let at = self.pending.iter().position(|(id, _)| *id == part);
        match at.and_then(|at| self.pending.remove(at)) {
            Some((_, Event::ToolInputDelta { .. })) if self.pending.is_empty() => {
                self.sleep = None;
            }
            Some((_, Event::ToolInputDelta { .. })) | None => {}
            Some((_, event)) => self.publish(emit, event),
        }
    }

    fn flush_all(&mut self, emit: &dyn Emit) {
        let mut published = false;
        for (_, event) in self.pending.drain(..) {
            if !matches!(event, Event::ToolInputDelta { .. }) {
                emit.live(event);
                published = true;
            }
        }
        if published {
            self.next_emit_at = Some(Instant::now() + LIVE_DELTA_INTERVAL);
        }
        self.sleep = None;
    }

    fn publish(&mut self, emit: &dyn Emit, event: Event) {
        emit.live(event);
        let at = Instant::now() + LIVE_DELTA_INTERVAL;
        self.next_emit_at = Some(at);
        if self.pending.is_empty() {
            self.sleep = None;
        } else {
            self.arm(at);
        }
    }

    fn arm(&mut self, at: Instant) {
        match &mut self.sleep {
            Some(sleep) => sleep.as_mut().reset(at),
            None => self.sleep = Some(Box::pin(tokio::time::sleep_until(at))),
        }
    }
}

struct ReasoningTimer<'a> {
    deadline: &'a RunDeadline,
    stage: Stage,
    sleep: Pin<Box<Sleep>>,
}

fn reasoning_cut_wait(deadline: &RunDeadline, session: SessionId) -> Option<(Duration, Stage)> {
    let (delay, stage) = deadline.next_checkpoint(session)?;
    let raw_wait = delay.max(deadline.reasoning_grace());
    if stage != Stage::WrapUp {
        return Some((raw_wait, stage));
    }
    let wrap_up_floor = Duration::from_secs(90)
        .min(deadline.remaining().saturating_sub(deadline.final_window()) / 2);
    Some((raw_wait.max(wrap_up_floor), stage))
}

async fn drain(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    session: SessionId,
    message: MessageId,
    mut stream: BatchEventStream,
    drained: &mut CompleteBuilder,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    // Armed once, by the round's first reasoning: waiting for the first
    // byte is never cut, and a stream that keeps reasoning still meets it.
    let mut checkpoint: Option<ReasoningTimer> = None;
    let mut expired = None;
    let mut live = LiveDeltas::default();
    let mut batch = Vec::new();
    'reads: loop {
        if drained.saw_text_part || drained.saw_tool_start || drained.finish.is_some() {
            checkpoint = None;
            expired = None;
        }
        let item = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drained.finish = Some(FinishReason::Cancelled);
                break;
            }
            // Give already-ready reads a bounded chance to disarm an expired
            // checkpoint, even when the stream keeps producing reasoning.
            Some(stage) = async {
                let ReasoningTimer { deadline, stage: next, sleep } = checkpoint.as_mut()?;
                sleep.await;
                // A late wake can find the run past the stage it waited for.
                Some(deadline.stage().max(*next).min(Stage::Final))
            }, if checkpoint.is_some() && expired.is_none() => {
                expired = Some((stage, 16));
                continue;
            }
            Some(()) = async {
                live.sleep.as_mut()?.await;
                Some(())
            }, if live.sleep.is_some() => {
                live.emit_next(emit);
                continue;
            }
            ready = async {
                if let Some((_, polls_left)) = &mut expired {
                    if *polls_left == 0 {
                        return None;
                    }
                    *polls_left -= 1;
                    stream.next().now_or_never()
                } else {
                    Some(stream.next().await)
                }
            } => match ready {
                Some(Some(item)) => item,
                Some(None) => break,
                None => {
                    if let Some((stage, _)) = expired {
                        let reasoning = drained
                            .reasoned
                            .iter()
                            .chain(drained.reasoning.0.iter().map(|(_, body)| body))
                            .filter(|body| !body.is_empty())
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        drained.deadline_cut = Some(DeadlineCut { stage, reasoning });
                        drained.finish = Some(FinishReason::Stop);
                    }
                    break;
                }
            },
        };
        let events = match item {
            Ok(events) => events,
            // Every decoder's final frame is its last meaningful one: a body
            // that breaks after it loses nothing, and the round is complete.
            Err(ProviderError::StreamInterrupted(error)) if drained.finish.is_some() => {
                tracing::warn!(%session, "stream broke after its final frame: {error}");
                break;
            }
            Err(error) => {
                live.flush_all(emit);
                // Keep what streamed before the failure.
                persist_open(session, message, drained, &mut batch);
                if !batch.is_empty() {
                    emit.emit(session, batch).await?;
                }
                return Err(error.into());
            }
        };
        for event in events {
            if cancel.is_cancelled() {
                drained.finish = Some(FinishReason::Cancelled);
                break 'reads;
            }
            match event {
                Event::MessageFinished {
                    finish: reported,
                    tokens: reported_tokens,
                    ..
                } => {
                    drained.finish = Some(reported);
                    if let Some(update) = reported_tokens {
                        drained
                            .tokens
                            .get_or_insert_with(TokenUsage::default)
                            .merge(update);
                    }
                }
                Event::TextStart { part, .. } => {
                    drained.saw_text_part = true;
                    drained.text.0.push((part, String::new()));
                    emit.live(event.clone());
                    batch.push(event);
                }
                Event::TextDelta {
                    part, ref delta, ..
                } => {
                    drained.saw_text_part = true;
                    drained.saw_text |= !delta.is_empty();
                    drained.text.append(part, delta);
                    live.push(emit, event);
                }
                Event::TextEnd { part, .. } => {
                    // The completion hook can publish a replacement for this part.
                    live.flush_part(emit, part);
                    let Some(mut body) = drained.text.take(part) else {
                        emit.live(event);
                        continue;
                    };
                    if let Some(complete) = complete
                        && let Some(replacement) = complete
                            .complete(session, message, part, body.clone())
                            .await
                    {
                        drained.saw_text |= !replacement.is_empty();
                        emit.live(Event::TextReplace {
                            session,
                            message,
                            part,
                            text: replacement.clone(),
                        });
                        body = replacement;
                    }
                    emit.live(event);
                    batch.extend(text_tail(session, message, part, body));
                    // A completion hook can yield past the pacing deadline.
                    // Give a due frame the same priority as between reads.
                    if complete.is_some()
                        && !cancel.is_cancelled()
                        && live
                            .sleep
                            .as_mut()
                            .is_some_and(|sleep| sleep.as_mut().now_or_never().is_some())
                    {
                        live.emit_next(emit);
                    }
                }
                Event::ToolInputStart { .. } => {
                    live.flush_all(emit);
                    drained.saw_tool_start = true;
                    emit.live(event.clone());
                    batch.push(event);
                }
                Event::ToolInputDelta {
                    part, ref delta, ..
                } => {
                    drained.tool_input.entry(part).or_default().push_str(delta);
                    live.push(emit, event);
                }
                Event::ReasoningStart { part, .. } => {
                    live.flush_all(emit);
                    drained.reasoning.0.push((part, String::new()));
                    emit.live(event.clone());
                    batch.push(event);
                }
                Event::ReasoningDelta { part, delta, .. } => {
                    if !(delta.is_empty()
                        || drained.finish.is_some()
                        || drained.saw_reasoning
                        || drained.saw_text_part
                        || drained.saw_tool_start)
                    {
                        drained.saw_reasoning = true;
                        // A step that starts near or past the checkpoint gets the
                        // grace to finish thinking (docs/kernel.md).
                        checkpoint = crate::tool::deadline::current().and_then(|deadline| {
                            let (wait, stage) = reasoning_cut_wait(deadline, session)?;
                            Some(ReasoningTimer {
                                deadline,
                                stage,
                                sleep: Box::pin(tokio::time::sleep(wait)),
                            })
                        });
                    }
                    drained.reasoning.append(part, &delta);
                    live.push(
                        emit,
                        Event::ReasoningDelta {
                            session,
                            message,
                            part,
                            delta,
                        },
                    );
                }
                Event::ReasoningEnd {
                    part,
                    provider_data,
                    ..
                } => {
                    live.flush_part(emit, part);
                    let body = drained.reasoning.take(part).unwrap_or_default();
                    drained.reasoned.push(body.clone());
                    if provider_data.is_some() {
                        drained.replayable.push(part);
                    }
                    batch.extend(reasoning_events(
                        session,
                        message,
                        part,
                        body,
                        provider_data,
                    ));
                }
                Event::ToolCallRequested {
                    part,
                    call,
                    ref name,
                    ref input,
                    ..
                } => {
                    drained.saw_tool_start = true;
                    live.flush_part(emit, part);
                    drained.tool_calls.push(ToolCall {
                        part,
                        call,
                        name: name.to_string(),
                        input: input.clone(),
                        raw_input: drained
                            .tool_input
                            .remove(&part)
                            .filter(|raw| !raw.trim().is_empty())
                            .map(Into::into),
                    });
                    batch.push(event);
                }
                event => {
                    live.flush_all(emit);
                    batch.push(event);
                }
            }
        }
    }
    live.flush_all(emit);
    persist_open(session, message, drained, &mut batch);
    if drained.deadline_cut.is_some() && !drained.replayable.is_empty() {
        // No answer or call of the cut step follows its reasoning, and a route
        // that replays the reasoning would pair it with a later step's: keep
        // the text, drop the replay data (docs/kernel.md).
        batch.extend(drained.replayable.iter().map(|&part| Event::ReasoningEnd {
            session,
            message,
            part,
            provider_data: None,
        }));
    }
    if !drained.tool_calls.is_empty() && drained.finish != Some(FinishReason::Cancelled) {
        emit.emit_before_tools(session, batch).await?;
    } else if !batch.is_empty() {
        emit.emit(session, batch).await?;
    }
    Ok(())
}

/// Finish compacting text and reasoning parts whose end never arrived.
fn persist_open(
    session: SessionId,
    message: MessageId,
    drained: &mut CompleteBuilder,
    batch: &mut Vec<Event>,
) {
    for (part, body) in std::mem::take(&mut drained.text.0) {
        batch.extend(text_tail(session, message, part, body));
    }
    for (part, body) in std::mem::take(&mut drained.reasoning.0) {
        batch.extend(reasoning_events(session, message, part, body, None));
    }
}

fn text_tail(session: SessionId, message: MessageId, part: PartId, text: String) -> Vec<Event> {
    vec![
        Event::TextReplace {
            session,
            message,
            part,
            text,
        },
        Event::TextEnd {
            session,
            message,
            part,
        },
    ]
}

fn reasoning_events(
    session: SessionId,
    message: MessageId,
    part: PartId,
    text: String,
    provider_data: Option<serde_json::Value>,
) -> Vec<Event> {
    vec![
        Event::ReasoningReplace {
            session,
            message,
            part,
            text,
        },
        Event::ReasoningEnd {
            session,
            message,
            part,
            provider_data,
        },
    ]
}

/// Events for one completed system message in the transcript.
pub fn system_message_events(session: SessionId, message: MessageId, text: String) -> Vec<Event> {
    let part = PartId::new();
    vec![
        Event::MessageStarted {
            session,
            message,
            role: Role::System,
            agent: None,
            model: None,
        },
        Event::TextStart {
            session,
            message,
            part,
        },
        Event::TextDelta {
            session,
            message,
            part,
            delta: text,
        },
        Event::TextEnd {
            session,
            message,
            part,
        },
        Event::MessageFinished {
            session,
            message,
            role: Role::System,
            finish: FinishReason::Stop,
            tokens: None,
            cause: None,
        },
    ]
}

#[cfg(test)]
mod read_in_code_tests {
    use super::*;
    use std::{hint::black_box, time::Instant};

    #[test]
    #[ignore = "serial release baseline"]
    fn read_in_code_text_accumulation() {
        const COUNT: usize = 16384;
        for sample in 0..5 {
            for parts in [1, 4] {
                let part = PartId::new();
                let mut open = Open((1..parts).map(|_| (PartId::new(), String::new())).collect());
                open.0.push((part, String::new()));
                let text = "x".repeat(32);
                let t = Instant::now();
                for _ in 0..COUNT {
                    open.append(black_box(part), black_box(&text));
                }
                let ns = t.elapsed().as_secs_f64() * 1e9 / COUNT as f64;
                assert_eq!(
                    open.take(part).map(|body| body.len()),
                    Some(COUNT * text.len())
                );
                println!("accumulation sample={sample} open_parts={parts} ns={ns:.3}");
            }
        }
    }
}

#[cfg(test)]
#[path = "round_live_tests.rs"]
mod live_tests;
