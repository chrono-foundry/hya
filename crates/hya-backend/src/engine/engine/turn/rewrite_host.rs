//! Full mode's side of the rewrite contract (`hya_tool::rewrite`): the
//! services the kernel's reduction and its extensions (the `hya/compaction`
//! bundle) call back into.
//!
//! The contract carries host failures as `ToolError`. Each service here also
//! records the original [`CoreError`] in [`HostErrors`], so a failed rewrite
//! ends the turn with that error (a stale actor claim) rather than a
//! flattened one.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use hya_native_v3_wire::domain::{ActorClaim, Event, Message, ModelRef, Projection, SessionId};
use hya_provider::{ProviderError, ProviderRouter, router::ResolvedRoute};
use hya_tool::rewrite::{
    CompactionHooks, ModelHost, ModelWindow, SessionLog, ToolError, Transcript,
};

use super::super::summary::summary_messages;
use super::super::{AgentSpec, SessionEngine};
use super::messages::AttachmentData;
use crate::core::error::CoreError;
use crate::core::kernel::request::projection_to_messages;
use crate::engine::hooks::{
    NativeCompactionAfterInput, NativeCompactionBeforeInput, NativeCompactionTrigger,
};
use futures::future::BoxFuture;

/// The window of `model`'s route, when it advertises one.
pub(in crate::engine::engine) fn model_window(
    router: &ProviderRouter,
    model: &ModelRef,
) -> Option<ModelWindow> {
    router.route(model).as_deref().map(resolved_window)
}

pub(super) fn resolved_window(route: &ResolvedRoute) -> ModelWindow {
    let caps = route.capabilities();
    ModelWindow {
        max_context: caps.max_context,
        usage_reporting: caps.usage_reporting,
        reasoning_replay: route.reasoning_replay_policy(),
        sends_tool_images: route.sends_tool_images(),
    }
}

/// The last host error one rewrite saw, in its original type.
#[derive(Default)]
pub(in crate::engine::engine) struct HostErrors(Mutex<Option<CoreError>>);

impl HostErrors {
    /// Keep `error` and hand the rewriter its `ToolError` form.
    fn record(&self, error: CoreError) -> ToolError {
        let tool = ToolError::Other(error.to_string());
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        tool
    }

    /// The error a failed rewrite ends with: the host error behind `error`,
    /// when the host raised one.
    pub(in crate::engine::engine) fn into_error(self, error: ToolError) -> CoreError {
        self.0
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| error.into())
    }
}

/// The session log a rewrite appends to, under the turn's actor claim.
pub(in crate::engine::engine) struct TurnLog<'a> {
    pub(in crate::engine::engine) engine: &'a SessionEngine,
    pub(in crate::engine::engine) actor_claim: Option<&'a ActorClaim>,
    pub(in crate::engine::engine) errors: &'a HostErrors,
}

// `SessionLog` is hya-tool's `#[async_trait]` trait. Each method spells out the
// expanded early-bound signature and returns a future boxed by an inherent fn,
// so rustc proves its `Send` once instead of under async_trait's where-clauses.
impl SessionLog for TurnLog<'_> {
    fn projection<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<Arc<Projection>, ToolError>>
    where
        'life0: 'async_trait,
    {
        self.log_projection(session)
    }

    fn append<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'async_trait, Result<(), ToolError>>
    where
        'life0: 'async_trait,
    {
        self.log_append(session, events)
    }
}

impl TurnLog<'_> {
    fn log_projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move {
            self.engine
                .store
                .read_projection_shared(session)
                .await
                .map_err(|error| self.errors.record(error.into()))
        })
    }

    fn log_append<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move {
            self.engine
                .emit_batch_for_actor(self.actor_claim, session, events)
                .await
                .map_err(|error| self.errors.record(error))
        })
    }
}

/// The two compaction hook points of the session's active hook chain. The
/// reduction runs only on overflow and has no summarizer prompt to replace,
/// so a hook's reply is ignored.
// `CompactionHooks` is hya-tool's `#[async_trait]` trait. Each method spells out the
// expanded early-bound signature and returns a future boxed by an inherent fn,
// so rustc proves its `Send` once instead of under async_trait's where-clauses.
impl CompactionHooks for SessionEngine {
    fn before<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        tokens: usize,
    ) -> BoxFuture<'async_trait, ()>
    where
        'life0: 'async_trait,
    {
        self.compaction_hooks_before(session, tokens)
    }

    fn after<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        summary_tokens: usize,
    ) -> BoxFuture<'async_trait, ()>
    where
        'life0: 'async_trait,
    {
        self.compaction_hooks_after(session, summary_tokens)
    }
}

impl SessionEngine {
    fn compaction_hooks_before<'a>(
        &'a self,
        session: SessionId,
        tokens: usize,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(hooks) = self.active_hook_dispatcher(session) {
                hooks
                    .compaction_before(NativeCompactionBeforeInput {
                        session,
                        trigger: NativeCompactionTrigger::Overflow,
                        messages_token_estimate: tokens,
                    })
                    .await;
            }
        })
    }

    fn compaction_hooks_after<'a>(
        &'a self,
        session: SessionId,
        summary_tokens: usize,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(hooks) = self.active_hook_dispatcher(session) {
                hooks
                    .compaction_after(NativeCompactionAfterInput {
                        session,
                        summary_tokens,
                    })
                    .await;
            }
        })
    }
}

/// A rewrite's side model call, the route's native compaction.
pub(in crate::engine::engine) struct TurnModels<'a> {
    pub(in crate::engine::engine) router: &'a ProviderRouter,
    pub(in crate::engine::engine) resolved: Option<(&'a ModelRef, Option<&'a ResolvedRoute>)>,
    pub(in crate::engine::engine) errors: &'a HostErrors,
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
}

/// The messages a full-mode round sends: the agent's rendering of the
/// projection. A rewrite only removes context, so the round's prompt images
/// cover every projection the rewrite produces.
pub(in crate::engine::engine) struct TurnTranscript<'a> {
    pub(in crate::engine::engine) agent: &'a AgentSpec,
    pub(in crate::engine::engine) model: &'a ModelRef,
    pub(in crate::engine::engine) attachments: &'a AttachmentData,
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
pub(in crate::engine::engine) struct WindowTranscript;

#[async_trait]
impl Transcript for WindowTranscript {
    async fn messages(&self, projection: &Projection) -> Result<Vec<Message>, ToolError> {
        summary_messages(projection).map_err(|error| ToolError::Other(error.to_string()))
    }
}
