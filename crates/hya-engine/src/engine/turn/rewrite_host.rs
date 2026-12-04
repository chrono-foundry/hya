//! Full mode's side of the rewrite contract (`hya_tool::rewrite`): the
//! services the kernel's reduction and its extensions (the `hya/compaction`
//! bundle) call back into.
//!
//! The contract carries host failures as `ToolError`. Each service here also
//! records the original [`CoreError`] in [`HostErrors`], so a failed rewrite
//! ends the turn with that error (a stale actor claim) rather than a
//! flattened one.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use hya_proto::{
    ActorClaim, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Projection,
    SessionId,
};
use hya_provider::{CompletionRequest, ProviderError, ProviderRouter, router::ResolvedRoute};
use hya_tool::rewrite::{
    CompactionHooks, ModelHost, ModelWindow, SessionLog, ToolError, Transcript,
    effective_compact_window,
};
use tokio_util::sync::CancellationToken;

use super::super::summary::summary_messages;
use super::super::{AgentSpec, SessionEngine};
use super::messages::AttachmentData;
use crate::error::CoreError;
use crate::hooks::{
    NativeCompactionAfterInput, NativeCompactionBeforeInput, NativeCompactionTrigger,
};
use crate::kernel::request::projection_to_messages;

/// The window of `model`'s route, when it advertises one, capped by
/// `compact_max_context` for compaction thresholds.
pub(in crate::engine) fn model_window(
    router: &ProviderRouter,
    model: &ModelRef,
    compact_max_context: u32,
) -> Option<ModelWindow> {
    router
        .route(model)
        .as_deref()
        .map(|route| resolved_window(route, compact_max_context))
}

pub(super) fn resolved_window(route: &ResolvedRoute, compact_max_context: u32) -> ModelWindow {
    let caps = route.capabilities();
    ModelWindow {
        max_context: effective_compact_window(caps.max_context, compact_max_context),
        usage_reporting: caps.usage_reporting,
        reasoning_replay: route.reasoning_replay_policy(),
        sends_tool_images: route.sends_tool_images(),
    }
}

/// The last host error one rewrite saw, in its original type.
#[derive(Default)]
pub(in crate::engine) struct HostErrors(Mutex<Option<CoreError>>);

impl HostErrors {
    /// Keep `error` and hand the rewriter its `ToolError` form.
    fn record(&self, error: CoreError) -> ToolError {
        let tool = ToolError::Other(error.to_string());
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        tool
    }

    /// The error a failed rewrite ends with: the host error behind `error`,
    /// when the host raised one.
    pub(in crate::engine) fn into_error(self, error: ToolError) -> CoreError {
        self.0
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| error.into())
    }
}

/// The session log a rewrite appends to, under the turn's actor claim.
pub(in crate::engine) struct TurnLog<'a> {
    pub(in crate::engine) engine: &'a SessionEngine,
    pub(in crate::engine) actor_claim: Option<&'a ActorClaim>,
    pub(in crate::engine) errors: &'a HostErrors,
}

#[async_trait]
impl SessionLog for TurnLog<'_> {
    async fn projection(&self, session: SessionId) -> Result<Arc<Projection>, ToolError> {
        self.engine
            .store
            .read_projection_shared(session)
            .await
            .map_err(|error| self.errors.record(error.into()))
    }

    async fn append(&self, session: SessionId, events: Vec<Event>) -> Result<(), ToolError> {
        self.engine
            .emit_batch_for_actor(self.actor_claim, session, events)
            .await
            .map_err(|error| self.errors.record(error))
    }
}

/// The two compaction hook points of the session's active hook chain. The
/// reduction runs only on overflow and has no summarizer prompt to replace,
/// so a hook's reply is ignored.
#[async_trait]
impl CompactionHooks for SessionEngine {
    async fn before(&self, session: SessionId, tokens: usize) {
        if let Some(hooks) = self.active_hook_dispatcher(session) {
            hooks
                .compaction_before(NativeCompactionBeforeInput {
                    session,
                    trigger: NativeCompactionTrigger::Overflow,
                    messages_token_estimate: tokens,
                })
                .await;
        }
    }

    async fn after(&self, session: SessionId, summary_tokens: usize) {
        if let Some(hooks) = self.active_hook_dispatcher(session) {
            hooks
                .compaction_after(NativeCompactionAfterInput {
                    session,
                    summary_tokens,
                })
                .await;
        }
    }
}

/// Maximum wall-clock time allowed for one fail-open auto-rewrite summary call.
const SUMMARIZE_TIMEOUT: Duration = Duration::from_secs(120);

/// A rewrite's side model calls: route-native compaction and fail-open
/// structured summarization.
pub(in crate::engine) struct TurnModels<'a> {
    pub(in crate::engine) router: &'a ProviderRouter,
    pub(in crate::engine) resolved: Option<(&'a ModelRef, Option<&'a ResolvedRoute>)>,
    pub(in crate::engine) cancel: Option<&'a CancellationToken>,
    pub(in crate::engine) errors: &'a HostErrors,
}

#[async_trait]
impl ModelHost for TurnModels<'_> {
    async fn compact_window(
        &self,
        model: &ModelRef,
        messages: &[Message],
    ) -> Result<Option<String>, ToolError> {
        let window = match self.resolved {
            Some((current, Some(route))) if current == model => {
                route.compact(model, messages, None).await
            }
            Some((current, None)) if current == model => {
                Err(ProviderError::UnknownModel(model.to_string()))
            }
            _ => {
                self.router
                    .compact_if_supported(model, messages, None)
                    .await
            }
        }
        .map_err(|error| self.errors.record(error.into()))?;
        Ok(window.map(|window| hya_provider::format_responses_compact_system(&window.items)))
    }

    async fn summarize_window(
        &self,
        model: &ModelRef,
        system: &str,
        user: &str,
    ) -> Result<Option<String>, ToolError> {
        if self.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Ok(None);
        }
        let budget = match hya_tool::deadline::current() {
            Some(deadline) => {
                let share = deadline.remaining() / 4;
                if share < Duration::from_secs(5) {
                    return Ok(None);
                }
                SUMMARIZE_TIMEOUT.min(share)
            }
            None => SUMMARIZE_TIMEOUT,
        };
        let request = CompletionRequest {
            model: model.clone(),
            system: Some(system.to_string()),
            messages: vec![Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: user.to_string(),
                }],
            }],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
            reasoning: None,
            headers: Default::default(),
        };
        let run = async {
            let sid = SessionId::new();
            let mid = MessageId::new();
            let mut stream = match self.resolved {
                Some((current, Some(route))) if current == model => {
                    route.stream(request, sid, mid).await.ok()?
                }
                Some((current, None)) if current == model => return None,
                _ => self.router.stream(request, sid, mid).await.ok()?,
            };
            let mut text = String::new();
            let mut finish: Option<FinishReason> = None;
            while let Some(item) = stream.next().await {
                let Ok(event) = item else {
                    return None;
                };
                match event {
                    Event::TextDelta { delta, .. } => text.push_str(&delta),
                    Event::TextReplace {
                        text: replacement, ..
                    } => text = replacement,
                    Event::ToolInputStart { .. } | Event::ToolCallRequested { .. } => {
                        // Reject summaries that try to invoke tools.
                        return None;
                    }
                    Event::MessageFinished { finish: reason, .. } => finish = Some(reason),
                    _ => {}
                }
            }
            if !matches!(finish, None | Some(FinishReason::Stop)) {
                return None;
            }
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let result = match self.cancel {
            Some(cancel) => tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                summary = tokio::time::timeout(budget, run) => summary.ok().flatten(),
            },
            None => tokio::time::timeout(budget, run).await.ok().flatten(),
        };
        Ok(result)
    }
}

/// The messages a full-mode round sends: the agent's rendering of the
/// projection. A rewrite only removes context, so the round's prompt images
/// cover every projection the rewrite produces.
pub(in crate::engine) struct TurnTranscript<'a> {
    pub(in crate::engine) agent: &'a AgentSpec,
    pub(in crate::engine) model: &'a ModelRef,
    pub(in crate::engine) attachments: &'a AttachmentData,
}

#[async_trait]
impl Transcript for TurnTranscript<'_> {
    async fn messages(&self, projection: &Projection) -> Result<Vec<Message>, ToolError> {
        Ok(projection_to_messages(
            &self.agent.name,
            projection,
            self.model,
            self.attachments,
        ))
    }
}

/// What `/summarize` folds: the session's current context window.
pub(in crate::engine) struct WindowTranscript;

#[async_trait]
impl Transcript for WindowTranscript {
    async fn messages(&self, projection: &Projection) -> Result<Vec<Message>, ToolError> {
        summary_messages(projection).map_err(|error| ToolError::Other(error.to_string()))
    }
}
