//! Per-turn extensions to the kernel's round callbacks.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::provider::{CompletionRequest, router::BatchEventStream};
use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, MessageId, ModelRef, SessionId, ToolCallId, ToolName,
};
use tokio_util::sync::CancellationToken;

use super::route::{ExplicitTurnRoute, core_route_failure_class, provider_route_failure_class};
use super::{SessionEngine, TurnRoutes};
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::Failure;
use futures::future::BoxFuture;

pub(super) struct OpenRequest<'a> {
    pub(super) routes: &'a mut TurnRoutes,
    pub(super) request: &'a mut CompletionRequest,
    pub(super) body_cache: &'a mut crate::provider::http::RequestBodyCache,
    pub(super) tokens: &'a mut crate::core_kernel::kernel::request::RequestTokenEstimate,
    pub(super) session: SessionId,
    pub(super) message: MessageId,
}

pub(super) type Opened = (BatchEventStream, ModelRef);

pub(super) trait TurnHook: Send {
    fn before_round<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { Ok(()) })
    }

    fn before_open<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { Ok(()) })
    }

    fn open<'a, 'b>(
        &'a mut self,
        _input: &'a mut OpenRequest<'b>,
    ) -> BoxFuture<'a, Result<Option<Opened>, CoreError>> {
        Box::pin(async move { Ok(None) })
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
}

/// The engine's own turn hook entries: `Route` (a request's explicit model
/// route) and, for a fenced turn, `Claim` (the fence re-validated before each round and stream).
pub(super) fn entries<'a>(
    engine: &'a SessionEngine,
    claim: Option<&'a ActorClaim>,
    route: Option<&'a ExplicitTurnRoute>,
    cancel: &'a CancellationToken,
) -> Vec<Box<dyn TurnHook + 'a>> {
    let mut entries: Vec<Box<dyn TurnHook>> = Vec::new();
    if let Some(route) = route {
        entries.push(Box::new(Route {
            engine,
            route,
            cancel,
            candidate: None,
        }));
    }
    if let Some(claim) = claim {
        entries.push(Box::new(Claim { engine, claim }));
    }
    entries
}

/// The first offered tool that ends the turn (the deadline notice names it).
pub(super) fn delivery_tool<'a>(
    resources: &crate::engine::runtime_registry::CompiledResourceView,
    offered: &'a [hya_native_v3_wire::domain::ToolSchema],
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
pub(in crate::engine::engine) struct UserCall {
    /// The assistant message of the call's turn.
    pub(in crate::engine::engine) message: MessageId,
    pub(in crate::engine::engine) call: ToolCallId,
    pub(in crate::engine::engine) name: ToolName,
    pub(in crate::engine::engine) input: serde_json::Value,
    /// Optional explicit agent override from `ShellTurn.agent`.
    pub(in crate::engine::engine) agent_override: Option<AgentName>,
    /// Diagnostic error captured when the user's call fails, is denied, or is vetoed.
    pub(in crate::engine::engine) error: Arc<Mutex<Option<String>>>,
}

struct Claim<'a> {
    engine: &'a SessionEngine,
    claim: &'a ActorClaim,
}

impl TurnHook for Claim<'_> {
    fn before_round<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.engine.validate_actor_claim(Some(self.claim)).await })
    }

    fn before_open<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.engine.validate_actor_claim(Some(self.claim)).await })
    }
}

struct Route<'a> {
    engine: &'a SessionEngine,
    route: &'a ExplicitTurnRoute,
    cancel: &'a CancellationToken,
    candidate: Option<usize>,
}

impl TurnHook for Route<'_> {
    fn open<'a, 'b>(
        &'a mut self,
        input: &'a mut OpenRequest<'b>,
    ) -> BoxFuture<'a, Result<Option<Opened>, CoreError>> {
        Box::pin(async move {
            match self
                .engine
                .stream_with_explicit_route(input, self.route, self.candidate)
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
        })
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
