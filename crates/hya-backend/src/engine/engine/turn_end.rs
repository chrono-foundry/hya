//! Turn termination: the end-event invariant, the graceful drain, and the
//! user stop.
//!
//! Invariant: the turn that admitted a prompt answers it with an assistant
//! start/finish pair, even when stopped or failed before its message started;
//! a turn that admitted nothing never answers. Every assistant message ends
//! exactly once, and every non-terminal tool part reaches a terminal state.
//! A turn that does not end on its own (cancel, provider/runtime error) is
//! closed here with a [`FinishCause`]; a process
//! stop drains every in-flight turn in every session; a crash is repaired by
//! the next runtime owner (`SessionStore::recover_interrupted_turns`).

use std::sync::Arc;
use std::time::Duration;

use hya_native_v3_wire::domain::{
    ActorClaim, Event, FinishCause, FinishReason, MessageId, PartProjection, Role, SessionId,
    ToolPartState,
};

use super::SessionEngine;
use crate::core::error::CoreError;

/// How long a graceful stop waits for cancelled turns to end on their own
/// before closing whatever is still open itself.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

/// Result of [`SessionEngine::drain_turns`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TurnDrainReport {
    /// Sessions whose in-flight turn was cancelled by the drain.
    pub cancelled: Vec<SessionId>,
    /// Sessions whose turn had not ended by the deadline; their open messages
    /// were closed by the drain itself.
    pub stragglers: Vec<SessionId>,
}

/// The `cause` a failed turn records next to `finish: error`.
pub(crate) fn error_cause(error: &CoreError) -> Option<FinishCause> {
    match error {
        CoreError::Provider(_) => Some(FinishCause::ProviderError),
        _ => None,
    }
}

/// Stable machine code recorded on the `Error` event of a failed turn.
pub(crate) fn error_code(error: &CoreError) -> &'static str {
    match error {
        CoreError::Provider(error)
            if crate::engine::ModelFailureClass::of(error)
                == crate::engine::ModelFailureClass::Auth =>
        {
            "provider_auth"
        }
        CoreError::Provider(_) => "provider_error",
        CoreError::Tool(error) if matches!(&**error, hya_tool::ToolError::Overloaded(_)) => {
            "overloaded"
        }
        CoreError::Tool(_) => "tool_error",
        CoreError::Store(_) => "store_error",
        CoreError::Bundle(_) => "bundle_error",
        CoreError::RuntimeRefresh(_) => "runtime_refresh_error",
        CoreError::Cancelled => "cancelled",
        CoreError::AgentDefinitionMissing { .. } => "agent_definition_missing",
        CoreError::Invalid(_) | CoreError::BundleRefresh(_) => "invalid",
        CoreError::TurnAlreadyActive { .. } => "turn_already_active",
        // The failure keeps its own code; the bundle id is in the text.
        CoreError::BundleRuntime { source, .. } => error_code(source),
    }
}

/// Upper bound on the recorded error text. Provider messages are already
/// bounded (`ProviderError::HttpStatus` keeps a bounded body excerpt); this
/// caps anything else that reaches a failed turn.
const MAX_ERROR_TEXT: usize = 2_000;

/// The error text recorded on the `Error` event of a failed turn: the
/// error's display form, truncated on a char boundary.
pub(crate) fn error_text(error: &CoreError) -> String {
    let text = error.to_string();
    if text.len() <= MAX_ERROR_TEXT {
        return text;
    }
    let mut end = MAX_ERROR_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The empty assistant start/finish pair that answers an admitted prompt
/// whose turn ended before its assistant message started; `error` records a
/// failure between the two.
pub(crate) fn unstarted_answer(
    session: SessionId,
    message: MessageId,
    finish: FinishReason,
    cause: Option<FinishCause>,
    error: Option<Event>,
) -> Vec<Event> {
    let mut events = vec![Event::MessageStarted {
        session,
        message,
        role: Role::Assistant,
        agent: None,
        model: None,
    }];
    events.extend(error);
    events.push(Event::MessageFinished {
        session,
        message,
        role: Role::Assistant,
        finish,
        tokens: None,
        cause,
    });
    events
}

impl SessionEngine {
    /// Close a turn's still-open assistant message after `error` failed the
    /// turn: first a durable `Error { failed_message }` carrying the error's
    /// code and text (folded onto the message as `MessageProjection.error`),
    /// then `MessageFinished { finish: error, cause }`. The prompt the turn
    /// admitted gets an assistant start first; finished messages are left alone.
    pub(crate) async fn fail_turn_message(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        message: MessageId,
        error: &CoreError,
    ) -> Result<(), CoreError> {
        self.end_turn_message(
            actor_claim,
            session,
            message,
            FinishReason::Error,
            error_cause(error),
            None,
            Some(error),
        )
        .await
    }

    /// Cancel `session`'s in-flight turn and record `cause` on its closing
    /// `MessageFinished`. `false` when the session has no active turn.
    pub fn cancel_turn(&self, session: SessionId, cause: FinishCause) -> bool {
        self.turn_gate.cancel(session, cause)
    }

    /// Cancel `session`'s in-flight turn with `cause: user_cancel`. `false`
    /// when it had no active turn. [`stop_user_turn`](Self::stop_user_turn)
    /// also runs the `turn.stop` hooks and cancels the turns below it.
    pub(crate) fn cancel_user_turn(&self, session: SessionId) -> bool {
        self.cancel_turn(session, FinishCause::UserCancel)
    }

    /// Signal an active turn only if its current assistant message matches.
    pub(crate) fn cancel_user_turn_matching(&self, session: SessionId, message: MessageId) -> bool {
        self.turn_gate
            .cancel_matching(session, FinishCause::UserCancel, Some(message))
    }

    /// Stop the session and its active descendants, running stop hooks before cancellation.
    pub async fn stop_user_turn(&self, session: SessionId) -> bool {
        self.stop_user_turn_inner(session, true, self.turn_gate.active_leases())
            .await
    }

    /// Capture active leases now and return the deferred stop work for those leases.
    /// The caller signals the root separately before polling the returned future.
    pub(crate) fn finish_user_stop(
        self: &Arc<Self>,
        session: SessionId,
    ) -> impl Future<Output = ()> + Send + 'static {
        let leases = self.turn_gate.active_leases();
        let engine = self.clone();
        async move {
            engine.stop_user_turn_inner(session, false, leases).await;
        }
    }

    async fn stop_user_turn_inner(
        &self,
        session: SessionId,
        signal_root: bool,
        leases: Vec<(SessionId, u64)>,
    ) -> bool {
        let mut cancelled = match self.session_hook_dispatcher(session) {
            Some(hooks) => {
                hooks
                    .turn_stop(crate::engine::hooks::NativeTurnStopInput {
                        session,
                        cause: FinishCause::UserCancel,
                    })
                    .await
            }
            None => false,
        };
        if signal_root {
            cancelled |= self.cancel_user_turn(session);
        }
        for (active, id) in leases {
            if active != session && self.descends_from(active, session).await {
                cancelled |= self
                    .turn_gate
                    .cancel_lease(active, id, FinishCause::UserCancel);
            }
        }
        cancelled
    }

    /// Whether `ancestor` is a parent, grandparent, ... of `session`.
    async fn descends_from(&self, session: SessionId, ancestor: SessionId) -> bool {
        let mut current = session;
        // Bounded like `session_lineage`: a corrupt parent cycle ends here.
        for _ in 0..1024 {
            let parent = match self.store.cached_parent(current) {
                Some(parent) => Ok(parent),
                None => {
                    self.store
                        .with_projection(current, |projection| projection.session.parent)
                        .await
                }
            };
            match parent {
                Ok(Some(parent)) if parent == ancestor => return true,
                Ok(Some(parent)) => current = parent,
                Ok(None) => return false,
                Err(error) => {
                    tracing::warn!(%session, %error, "user stop could not read a session's parent");
                    return false;
                }
            }
        }
        false
    }

    /// The `run.headless` pending-work lines for `session` at `phase`.
    pub(crate) async fn headless_run_lines(
        &self,
        session: SessionId,
        phase: crate::engine::hooks::HeadlessRunPhase,
    ) -> Vec<String> {
        match self.session_hook_dispatcher(session) {
            Some(hooks) => {
                hooks
                    .headless_run(crate::engine::hooks::NativeHeadlessRunInput { session, phase })
                    .await
            }
            None => Vec::new(),
        }
    }

    /// Stop `session`'s in-flight turn with `cause` and wait (up to
    /// `deadline`) for it to close its own message; a turn still running at
    /// the deadline has its open messages closed here, as a drain would.
    /// `false` when the session had no active turn.
    #[cfg(test)]
    pub(crate) async fn stop_turn(
        &self,
        session: SessionId,
        cause: FinishCause,
        deadline: Duration,
    ) -> bool {
        if !self.turn_gate.cancel(session, cause) {
            return false;
        }
        let until = tokio::time::Instant::now() + deadline;
        if self.turn_gate.wait_released(session, until).await {
            return true;
        }
        if let Some(message) = self.turn_gate.message(session) {
            if let Err(error) = self
                .close_turn_message(None, session, message, FinishReason::Cancelled, Some(cause))
                .await
            {
                tracing::error!(%session, %error, "turn stop failed");
            }
        } else if let Ok(envelopes) = self
            .store
            .close_open_turns(session, cause, "stopped: the stop deadline passed")
            .await
        {
            self.publish_envelopes(envelopes);
        }
        true
    }

    /// Wait for a session's turn owner to leave, without synthesizing terminal
    /// events or treating a still-running writer as settled.
    pub(crate) async fn wait_turn_idle(&self, session: SessionId, deadline: Duration) -> bool {
        self.turn_gate
            .wait_released(session, tokio::time::Instant::now() + deadline)
            .await
    }

    /// Whether a drain has begun (new turns are refused), and with which cause.
    #[must_use]
    pub fn draining(&self) -> Option<FinishCause> {
        self.turn_gate.draining()
    }

    /// First, synchronous step of a drain: refuse every new turn and cancel
    /// every in-flight turn with `cause`. Returns the cancelled sessions.
    /// [`drain_turns`](Self::drain_turns) does this and then waits.
    pub fn begin_drain(&self, cause: FinishCause) -> Vec<SessionId> {
        self.turn_gate.begin_drain(cause)
    }

    /// The cause of the drain [`begin_drain`](Self::begin_drain) started, if any.
    #[must_use]
    pub(crate) fn drain_cause(&self) -> Option<FinishCause> {
        self.turn_gate.draining()
    }

    /// Gracefully stop every in-flight turn in every session.
    ///
    /// Refuses new turns from now on, cancels each active turn with `cause`
    /// (each turn then closes its own message: `MessageFinished { cancelled,
    /// cause }`, open tool parts errored),
    /// and waits up to `deadline` for them to end. A turn still running at the
    /// deadline has its open messages closed here instead.
    pub(crate) async fn drain_turns(
        &self,
        cause: FinishCause,
        deadline: Duration,
    ) -> TurnDrainReport {
        let cancelled = self.turn_gate.begin_drain(cause);
        let until = tokio::time::Instant::now() + deadline;
        let mut report = TurnDrainReport {
            cancelled,
            stragglers: Vec::new(),
        };
        if self.turn_gate.wait_idle(until).await {
            return report;
        }
        report.stragglers = self.turn_gate.active_sessions();
        for session in &report.stragglers {
            if let Some(message) = self.turn_gate.message(*session) {
                if let Err(error) = self
                    .close_turn_message(
                        None,
                        *session,
                        message,
                        FinishReason::Cancelled,
                        Some(cause),
                    )
                    .await
                {
                    tracing::error!(%session, %error, "turn drain failed");
                }
            } else if let Ok(envelopes) = self
                .store
                .close_open_turns(*session, cause, "stopped: the drain deadline passed")
                .await
            {
                self.publish_envelopes(envelopes);
            }
        }
        report
    }

    /// Close one assistant message a turn could not finish itself: error its
    /// pending/running tool parts, cancel the members those tool calls
    /// spawned, then append its single `MessageFinished { finish, cause }`.
    /// Everything is checked against the folded log, so a message or part
    /// that already reached a terminal state is left alone.
    pub(crate) async fn close_turn_message(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        message: MessageId,
        finish: FinishReason,
        cause: Option<FinishCause>,
    ) -> Result<(), CoreError> {
        self.close_turn_message_with_tokens(actor_claim, session, message, finish, cause, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn close_turn_message_with_tokens(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        message: MessageId,
        finish: FinishReason,
        cause: Option<FinishCause>,
        tokens: Option<hya_native_v3_wire::domain::TokenUsage>,
    ) -> Result<(), CoreError> {
        self.end_turn_message(actor_claim, session, message, finish, cause, tokens, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn end_turn_message(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        message: MessageId,
        finish: FinishReason,
        cause: Option<FinishCause>,
        tokens: Option<hya_native_v3_wire::domain::TokenUsage>,
        error: Option<&CoreError>,
    ) -> Result<(), CoreError> {
        let message_guard = self.turn_gate.message_guard(session).await;
        let answers_prompt = self.turn_gate.answers_prompt(session, message);
        let projection = self.store.read_projection_shared(session).await?;
        let error_event = error.map(|error| Event::Error {
            session: Some(session),
            code: error_code(error).to_string(),
            message: error_text(error),
            failed_message: Some(message),
        });
        let Some(entry) = projection
            .session
            .messages
            .iter()
            .find(|entry| entry.id == message)
        else {
            if answers_prompt {
                let envelopes = self
                    .commit_events(
                        actor_claim,
                        session,
                        unstarted_answer(session, message, finish, cause, error_event),
                    )
                    .await?;
                drop(message_guard);
                self.publish_envelopes(envelopes);
            }
            return Ok(());
        };
        if entry.finish.is_some() {
            return Ok(());
        }
        let mut recorded_error = if let Some(error_event) = error_event {
            match self
                .commit_events(actor_claim, session, vec![error_event])
                .await
            {
                Ok(envelopes) => envelopes,
                Err(record) => {
                    // The finish is what clients wait for; never skip it.
                    tracing::warn!(%session, "turn error record was not appended: {record:#}");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let (reason, code) = match finish {
            FinishReason::Error => (
                "the turn failed before this tool call finished",
                "TURN_FAILED",
            ),
            _ => (
                "cancelled: the turn stopped before this tool call finished",
                "CANCELLED",
            ),
        };
        let mut events: Vec<_> = entry
            .parts
            .iter()
            .filter_map(|part| match part {
                PartProjection::Tool {
                    id,
                    call,
                    state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                    ..
                } => Some(Event::ToolError {
                    session,
                    message,
                    part: *id,
                    call: *call,
                    message_text: reason.to_string(),
                    value: Some(serde_json::json!({ "code": code })),
                    authorization: None,
                }),
                _ => None,
            })
            .collect();
        events.push(Event::MessageFinished {
            session,
            message,
            role: Role::Assistant,
            finish,
            tokens,
            cause,
        });
        let finished = self.commit_events(actor_claim, session, events).await;
        drop(message_guard);
        match finished {
            Ok(envelopes) => {
                recorded_error.extend(envelopes);
                self.publish_envelopes(recorded_error);
                Ok(())
            }
            Err(error) => {
                self.publish_envelopes(recorded_error);
                Err(error)
            }
        }
    }
}
