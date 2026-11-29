//! Per-turn extensions to the kernel's round callbacks.

use std::time::Duration;

use async_trait::async_trait;
use hya_proto::{
    ActorClaim, Event, FinishReason, MessageId, ModelRef, PartId, Role, SessionId, ToolCallId,
    ToolName,
};
use hya_provider::{CompletionRequest, EventStream, ProviderRouter};
use tokio_util::sync::CancellationToken;

use super::SessionEngine;
use super::route::{ExplicitTurnRoute, core_route_failure_class, provider_route_failure_class};
use crate::hooks::{HookPoint, NativeStreamPermit, NativeStreamPermitInput};
use crate::{CoreError, kernel::Failure};

pub(super) struct OpenRequest<'a> {
    pub(super) router: &'a ProviderRouter,
    pub(super) request: &'a CompletionRequest,
    pub(super) session: SessionId,
    pub(super) message: MessageId,
}

pub(super) type Opened = (EventStream, ModelRef);

#[async_trait]
pub(super) trait TurnHook: Send {
    async fn before_round(&mut self) -> Result<(), CoreError> {
        Ok(())
    }

    async fn before_open(&mut self) -> Result<(), CoreError> {
        Ok(())
    }

    async fn open(&mut self, _input: &OpenRequest<'_>) -> Result<Option<Opened>, CoreError> {
        Ok(None)
    }

    fn failed(
        &mut self,
        _failure: &Failure,
        _retry: &mut Option<Duration>,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    fn collected(&mut self) -> Result<(), CoreError> {
        Ok(())
    }

    /// Whether the turn ends after the current round's tool calls.
    fn done(&self) -> bool {
        false
    }
}

/// The engine's own turn hook entries: `UserRound` (the user's own call),
/// `Route` (a request's explicit model route), `HookPermit` (the hooks'
/// `model.stream.permit` guards), and, for a fenced turn, `Claim` (the fence
/// re-validated before each round and stream).
pub(super) fn entries<'a>(
    engine: &'a SessionEngine,
    session: SessionId,
    claim: Option<&'a ActorClaim>,
    route: Option<&'a ExplicitTurnRoute>,
    user_call: Option<UserCall>,
    cancel: &'a CancellationToken,
    depth: u32,
) -> Vec<Box<dyn TurnHook + 'a>> {
    let mut entries: Vec<Box<dyn TurnHook>> = Vec::new();
    // The user's own call opens no model stream, so it takes no stream permit.
    let opens_stream = user_call.is_none();
    if let Some(call) = user_call {
        entries.push(Box::new(UserRound(call)));
    }
    if let Some(route) = route {
        entries.push(Box::new(Route {
            engine,
            route,
            cancel,
            candidate: None,
        }));
    }
    if opens_stream {
        entries.push(Box::new(HookPermit {
            engine,
            session,
            depth,
            permits: None,
        }));
    }
    if let Some(claim) = claim {
        entries.push(Box::new(Claim { engine, claim }));
    }
    entries
}

/// The first offered tool that ends the turn (the deadline notice names it).
pub(super) fn delivery_tool<'a>(
    resources: &crate::runtime_registry::CompiledResourceView,
    offered: &'a [hya_proto::ToolSchema],
) -> Option<&'a str> {
    offered
        .iter()
        .map(|schema| schema.name.as_str())
        .find(|name| {
            resources
                .resolve_tool(name)
                .is_some_and(|tool| tool.tool.ends_turn())
        })
}

/// A tool call the user issued themself (`!cmd` runs `bash`).
#[derive(Clone, Debug)]
pub(in crate::engine) struct UserCall {
    /// The assistant message of the call's turn.
    pub(in crate::engine) message: MessageId,
    pub(in crate::engine) call: ToolCallId,
    pub(in crate::engine) name: ToolName,
    pub(in crate::engine) input: serde_json::Value,
}

/// Opens the turn's round as the user's call instead of a model stream, so
/// the call runs through the turn's tool gate like a model's, and ends the
/// turn after that round.
struct UserRound(UserCall);

#[async_trait]
impl TurnHook for UserRound {
    async fn open(&mut self, input: &OpenRequest<'_>) -> Result<Option<Opened>, CoreError> {
        let (session, message, part) = (input.session, input.message, PartId::new());
        let UserCall {
            call,
            name,
            input: args,
            ..
        } = self.0.clone();
        let events = [
            Event::ToolInputStart {
                session,
                message,
                part,
                call,
                name: name.clone(),
            },
            Event::ToolCallRequested {
                session,
                message,
                part,
                call,
                name,
                input: args,
                provider_data: None,
            },
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::ToolCalls,
                tokens: None,
                cause: None,
            },
        ];
        let stream: EventStream = Box::pin(futures::stream::iter(events.map(Ok)));
        Ok(Some((stream, input.request.model.clone())))
    }

    fn done(&self) -> bool {
        true
    }
}

struct Claim<'a> {
    engine: &'a SessionEngine,
    claim: &'a ActorClaim,
}

#[async_trait]
impl TurnHook for Claim<'_> {
    async fn before_round(&mut self) -> Result<(), CoreError> {
        self.engine.validate_actor_claim(Some(self.claim)).await
    }

    async fn before_open(&mut self) -> Result<(), CoreError> {
        self.engine.validate_actor_claim(Some(self.claim)).await
    }
}

/// The `model.stream.permit` guards of the hooks active for the turn, held
/// from opening a stream until it is collected or the round waits to retry.
struct HookPermit<'a> {
    engine: &'a SessionEngine,
    session: SessionId,
    depth: u32,
    permits: Option<Vec<NativeStreamPermit>>,
}

#[async_trait]
impl TurnHook for HookPermit<'_> {
    async fn before_open(&mut self) -> Result<(), CoreError> {
        if self.permits.is_some() {
            return Ok(());
        }
        let Some(hooks) = self
            .engine
            .active_hook_dispatcher(self.session)
            .filter(|hooks| hooks.handles(HookPoint::ModelStreamPermit))
        else {
            return Ok(());
        };
        let (root, _) = self.engine.session_lineage(self.session).await?;
        self.permits = Some(
            hooks
                .model_stream_permit(NativeStreamPermitInput {
                    session: self.session,
                    root,
                    depth: self.depth,
                })
                .await,
        );
        Ok(())
    }

    fn failed(
        &mut self,
        _failure: &Failure,
        retry: &mut Option<Duration>,
    ) -> Result<(), CoreError> {
        if retry.is_some() {
            self.permits = None;
        }
        Ok(())
    }

    fn collected(&mut self) -> Result<(), CoreError> {
        self.permits = None;
        Ok(())
    }
}

struct Route<'a> {
    engine: &'a SessionEngine,
    route: &'a ExplicitTurnRoute,
    cancel: &'a CancellationToken,
    candidate: Option<usize>,
}

#[async_trait]
impl TurnHook for Route<'_> {
    async fn open(&mut self, input: &OpenRequest<'_>) -> Result<Option<Opened>, CoreError> {
        match self
            .engine
            .stream_with_explicit_route(
                input.router,
                input.request,
                input.session,
                input.message,
                self.route,
                self.candidate,
            )
            .await
        {
            Ok((stream, index)) => {
                self.candidate = Some(index);
                Ok(Some((
                    stream,
                    self.route.route().candidates[index].model.clone(),
                )))
            }
            Err(error) => {
                if !self.cancel.is_cancelled() {
                    self.route
                        .finalize(Some(provider_route_failure_class(&error)))?;
                }
                Err(error.into())
            }
        }
    }

    fn failed(&mut self, failure: &Failure, retry: &mut Option<Duration>) -> Result<(), CoreError> {
        if !failure.step_started {
            // Opening already exhausted or recorded the explicit route.
            *retry = None;
        } else if retry.is_none() {
            self.route
                .finalize(Some(core_route_failure_class(&failure.error, self.cancel)))?;
        }
        Ok(())
    }

    fn collected(&mut self) -> Result<(), CoreError> {
        self.route.finalize(None)?;
        self.candidate = None;
        Ok(())
    }
}
