//! Turns a bundle drives through `HostTurnRunner::run_turn`.
//!
//! A fenced turn runs a resolved child runtime and keeps one sidecar for its
//! session across turns, until the fence that started it is released or
//! replaced. An unfenced turn runs on the session's own binding.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::domain::{ActorClaim, AgentName, FinishReason, MessageId, SessionId};
use hya_tool::{AgentDef, ResolvedTool};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{
    ExplicitTurnRoute, SessionEngine, TurnActivation, TurnLease, TurnRequestContext,
    scope_activation_hooks,
};
use crate::core::error::CoreError;
use crate::engine::hooks::HookChain;
use crate::engine::runtime_registry::BundleSourceIdentity;
use crate::engine::sidecar::{SidecarHandle, SidecarStart};
use crate::engine::{AgentResourcePolicy, AgentSpec, TurnBinding};

/// Async admission callback executed under the session's turn lease and after
/// any fenced sidecar reaches readiness, right before the turn loop runs.
pub(crate) type DrivenTurnAdmission = Box<
    dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<Option<MessageId>, CoreError>> + Send>>
        + Send,
>;

/// One bundle-driven turn, resolved by the host.
pub struct DrivenTurn {
    /// Agent spec the turn runs.
    pub agent: AgentSpec,
    /// Binding the turn's resources compile under.
    pub binding: TurnBinding,
    /// For a fenced turn, the child roster and resource policy resolved
    /// from its parent's binding.
    pub resolved: Option<(Arc<[AgentDef]>, AgentResourcePolicy)>,
    /// Fence of the turn.
    pub claim: Option<ActorClaim>,
    /// Guidance layer composed into the system prompt.
    pub guidance: Option<Arc<str>>,
    /// Explicit model route.
    pub route: Option<ExplicitTurnRoute>,
    /// The session's turn lease when the caller took it; otherwise the turn
    /// queues behind an active one.
    pub lease: Option<TurnLease>,
    /// The prompt the caller admitted for this turn, if any.
    pub admitted_prompt: Option<MessageId>,
}

/// How a driven turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrivenTurnEnd {
    /// The turn finished with this reason.
    Finished(FinishReason),
    /// The pre-turn admission callback returned `Ok(None)`, so no round ran.
    Skipped,
    /// The session's sidecar was lost; the turn was cancelled.
    SidecarLost,
    /// The session's sidecar was lost AND failed to terminate cleanly.
    SidecarLostStopFailed(String),
}

struct FencedSidecar {
    claim: ActorClaim,
    agent: AgentName,
    source: Option<(String, BundleSourceIdentity)>,
    handle: Box<dyn SidecarHandle>,
    tools: Arc<[ResolvedTool]>,
    hooks: Option<Arc<HookChain>>,
}

impl FencedSidecar {
    /// What a turn uses: the sidecar's tools, hooks, and loss token.
    fn share(&self) -> SharedSidecar {
        (
            Arc::clone(&self.tools),
            self.hooks.clone(),
            self.handle.loss_token(),
        )
    }
}

type SharedSidecar = (
    Arc<[ResolvedTool]>,
    Option<Arc<HookChain>>,
    Option<CancellationToken>,
);

enum SidecarSlot {
    Starting {
        claim: ActorClaim,
        cancel: CancellationToken,
        done: Arc<Notify>,
    },
    Ready(FencedSidecar),
}

struct StartGuard<'a> {
    sidecars: &'a FencedSidecars,
    session: SessionId,
    claim: ActorClaim,
    cancel: CancellationToken,
    done: Arc<Notify>,
    armed: bool,
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut slots = self.sidecars.lock();
        if matches!(
            slots.get(&self.session),
            Some(SidecarSlot::Starting { claim, .. }) if *claim == self.claim
        ) {
            slots.remove(&self.session);
        }
        drop(slots);
        self.done.notify_waiters();
    }
}

/// Sidecars of fenced sessions, kept across their driven turns.
#[derive(Default)]
pub struct FencedSidecars {
    slots: Mutex<HashMap<SessionId, SidecarSlot>>,
}

impl FencedSidecars {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SidecarSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Remove a kept sidecar when the next turn uses a different source or fence.
    fn take_stale(
        &self,
        session: SessionId,
        claim: &ActorClaim,
        agent: &AgentName,
        source: &Option<(String, BundleSourceIdentity)>,
    ) -> Option<FencedSidecar> {
        let mut slots = self.lock();
        match slots.get(&session) {
            Some(SidecarSlot::Ready(kept))
                if kept.claim != *claim
                    || kept.agent != *agent
                    || kept.source != *source
                    || !kept.handle.is_healthy() =>
            {
                match slots.remove(&session) {
                    Some(SidecarSlot::Ready(sidecar)) => Some(sidecar),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Remove the sidecar `claim` started, if it is still kept.
    fn take(&self, claim: &ActorClaim) -> Option<FencedSidecar> {
        let mut slots = self.lock();
        match slots.get(&claim.actor_id) {
            Some(SidecarSlot::Ready(kept)) if kept.claim == *claim => {
                match slots.remove(&claim.actor_id) {
                    Some(SidecarSlot::Ready(sidecar)) => Some(sidecar),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Register that `claim` is starting a persistent sidecar for `session`,
    /// serializing concurrent [`Self::release`] calls against startup (C9).
    fn begin_start(
        &self,
        session: SessionId,
        claim: ActorClaim,
        parent_cancel: &CancellationToken,
    ) -> StartGuard<'_> {
        let cancel = parent_cancel.child_token();
        let done = Arc::new(Notify::new());
        self.lock().insert(
            session,
            SidecarSlot::Starting {
                claim,
                cancel: cancel.clone(),
                done: Arc::clone(&done),
            },
        );
        StartGuard {
            sidecars: self,
            session,
            claim,
            cancel,
            done,
            armed: true,
        }
    }

    /// Publish a freshly started sidecar unless its start was cancelled or
    /// superseded while awaiting readiness (C9).
    fn finish_start(
        &self,
        mut guard: StartGuard<'_>,
        sidecar: FencedSidecar,
    ) -> Result<SharedSidecar, Box<FencedSidecar>> {
        guard.armed = false;
        let mut slots = self.lock();
        let still_starting = matches!(
            slots.get(&guard.session),
            Some(SidecarSlot::Starting { claim, .. }) if *claim == guard.claim
        );
        if guard.cancel.is_cancelled() || !still_starting {
            if still_starting {
                slots.remove(&guard.session);
            }
            drop(slots);
            guard.done.notify_waiters();
            return Err(Box::new(sidecar));
        }
        let shared = sidecar.share();
        slots.insert(guard.session, SidecarSlot::Ready(sidecar));
        drop(slots);
        guard.done.notify_waiters();
        Ok(shared)
    }

    /// Stop the sidecar `claim` started (or cancel and await an in-flight
    /// startup for `claim`), returning any shutdown error so callers can
    /// record a durable diagnostic.
    ///
    /// # Errors
    /// Propagates the sidecar handle's shutdown failure after logging it.
    pub(crate) async fn release_checked(&self, claim: &ActorClaim) -> Result<(), CoreError> {
        enum Action {
            Wait(tokio::sync::futures::OwnedNotified),
            Shutdown(FencedSidecar),
            Done,
        }
        loop {
            let action = {
                let mut slots = self.lock();
                match slots.get(&claim.actor_id) {
                    Some(SidecarSlot::Starting {
                        claim: starting_claim,
                        cancel,
                        done,
                    }) if starting_claim == claim => {
                        let cancel = cancel.clone();
                        let notified = Arc::clone(done).notified_owned();
                        drop(slots);
                        cancel.cancel();
                        Action::Wait(notified)
                    }
                    Some(SidecarSlot::Ready(kept)) if kept.claim == *claim => {
                        match slots.remove(&claim.actor_id) {
                            Some(SidecarSlot::Ready(sidecar)) => Action::Shutdown(sidecar),
                            _ => Action::Done,
                        }
                    }
                    _ => Action::Done,
                }
            };
            match action {
                Action::Wait(notified) => notified.await,
                Action::Shutdown(mut sidecar) => {
                    if let Err(error) = sidecar.handle.shutdown().await {
                        tracing::warn!(
                            session = %claim.actor_id,
                            %error,
                            "fenced sidecar did not stop"
                        );
                        return Err(error);
                    }
                    return Ok(());
                }
                Action::Done => return Ok(()),
            }
        }
    }

    /// Stop the sidecar `claim` started, if it is still kept (logging any error).
    pub(crate) async fn release(&self, claim: &ActorClaim) {
        let _ = self.release_checked(claim).await;
    }

    /// Stop the sidecar for a closed session, including any in-flight startup.
    pub(crate) async fn close_session(&self, session: SessionId) {
        let claim = match self.lock().get(&session) {
            Some(SidecarSlot::Starting { claim, .. }) => Some(*claim),
            Some(SidecarSlot::Ready(kept)) => Some(kept.claim),
            None => None,
        };
        if let Some(claim) = claim {
            self.release(&claim).await;
        }
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

impl SessionEngine {
    /// Run one bundle-driven turn on `session`.
    ///
    /// # Errors
    /// Fence, store, sidecar start, and turn failures.
    pub async fn run_driven_turn(
        &self,
        session: SessionId,
        turn: DrivenTurn,
        sidecars: &FencedSidecars,
        cancel: CancellationToken,
    ) -> Result<DrivenTurnEnd, CoreError> {
        self.run_driven_turn_with_admission(session, turn, sidecars, None, cancel)
            .await
    }

    /// Run one bundle-driven turn on `session`, executing `admission` (if
    /// provided) under the session's turn lease and after any fenced sidecar
    /// reaches readiness, right before the turn loop runs.
    ///
    /// # Errors
    /// Fence, store, sidecar start, admission, and turn failures.
    pub(crate) async fn run_driven_turn_with_admission(
        &self,
        session: SessionId,
        turn: DrivenTurn,
        sidecars: &FencedSidecars,
        admission: Option<DrivenTurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<DrivenTurnEnd, CoreError> {
        let DrivenTurn {
            agent,
            binding,
            resolved,
            claim,
            guidance,
            route,
            mut lease,
            mut admitted_prompt,
        } = turn;
        let (Some(claim), Some((agents, resources))) = (claim, resolved) else {
            if let Some(admit) = admission {
                // Hold the turn lease across admission unless the engine is
                // already draining (where `end_queued_turn` closes the
                // admitted wake prompt with `Shutdown` and records a resume).
                if lease.is_none() && self.turn_gate.draining().is_none() {
                    lease = self.begin_turn(session, &cancel).await?;
                    if lease.is_none() && self.turn_gate.draining().is_none() {
                        return Ok(DrivenTurnEnd::Finished(FinishReason::Cancelled));
                    }
                }
                match admit().await? {
                    Some(prompt) => admitted_prompt = Some(prompt),
                    None => return Ok(DrivenTurnEnd::Skipped),
                }
            }
            return self
                .run_turn_with_external_dirs_and_claim(
                    session,
                    &agent,
                    TurnActivation::Bound(binding),
                    TurnRequestContext {
                        lease,
                        ..TurnRequestContext::new(cancel, &[], guidance, claim.as_ref(), route)
                            .with_admitted_prompt(admitted_prompt)
                    },
                )
                .await
                .map(DrivenTurnEnd::Finished);
        };
        let claim = &claim;
        // The lease comes first so concurrent turns on the session take
        // turns with its one kept sidecar.
        let lease = match lease {
            Some(lease) => lease,
            None => match self.begin_turn(session, &cancel).await? {
                Some(lease) => lease,
                None => {
                    return self
                        .end_queued_turn(session, Some(claim), admitted_prompt.is_some(), &cancel)
                        .await
                        .map(DrivenTurnEnd::Finished);
                }
            },
        };
        self.validate_actor_claim(Some(claim)).await?;
        let source = binding.sidecar_source_identity(agent.name.as_str());
        if let Some(mut stale) = sidecars.take_stale(session, claim, &agent.name, &source) {
            let _ = stale.handle.terminate().await;
        }
        // The sidecar stays kept while turns use it, so `release` reaches it
        // mid-turn; only the lease holder inserts it.
        let kept = sidecars.lock().get(&session).and_then(|slot| match slot {
            SidecarSlot::Ready(sidecar) => Some(sidecar.share()),
            SidecarSlot::Starting { .. } => None,
        });
        let kept = match kept {
            Some(kept) => Some(kept),
            None => {
                let guard = sidecars.begin_start(session, *claim, &cancel);
                let start_cancel = guard.cancel.clone();
                let started = self
                    .start_fenced_sidecar(&binding, &agent, *claim, source, &start_cancel)
                    .await?;
                match started {
                    Some(sidecar) => match sidecars.finish_start(guard, sidecar) {
                        Ok(shared) => {
                            // C9: Re-verify claim validity after publication so a
                            // release that completed before insertion never leaves an
                            // orphaned live sidecar.
                            if let Err(error) = self.validate_actor_claim(Some(claim)).await {
                                if let Some(mut orphaned) = sidecars.take(claim) {
                                    let _ = orphaned.handle.terminate().await;
                                }
                                return Err(error);
                            }
                            Some(shared)
                        }
                        Err(mut orphaned) => {
                            let _ = orphaned.handle.terminate().await;
                            return Err(CoreError::Cancelled);
                        }
                    },
                    None => {
                        drop(guard);
                        None
                    }
                }
            }
        };
        let (tools, hooks, loss) = kept.unwrap_or_else(|| (Arc::from([]), None, None));
        if loss.as_ref().is_some_and(CancellationToken::is_cancelled) {
            let stop_err = if let Some(mut lost) = sidecars.take(claim) {
                lost.handle.terminate().await.err().map(|e| e.to_string())
            } else {
                None
            };
            return Ok(match stop_err {
                Some(err) => DrivenTurnEnd::SidecarLostStopFailed(err),
                None => DrivenTurnEnd::SidecarLost,
            });
        }
        // C4 / row 63: Admit durable work ONLY after the turn lease is held AND
        // the fenced sidecar has reached readiness.
        if let Some(admit) = admission {
            match admit().await? {
                Some(prompt) => admitted_prompt = Some(prompt),
                None => return Ok(DrivenTurnEnd::Skipped),
            }
        }
        let turn_cancel = cancel.child_token();
        let run = self.run_turn_with_external_dirs_and_claim(
            session,
            &agent,
            TurnActivation::Resolved {
                binding: binding.clone(),
                agents,
                resources,
                sidecar_tools: tools,
            },
            TurnRequestContext {
                lease: Some(lease),
                ..TurnRequestContext::new(turn_cancel.clone(), &[], guidance, Some(claim), route)
                    .with_admitted_prompt(admitted_prompt)
            },
        );
        let mut run = Box::pin(async move {
            match hooks {
                Some(hooks) => scope_activation_hooks(session, hooks, run).await,
                None => run.await,
            }
        });
        let lost = async {
            match &loss {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let end = tokio::select! {
            biased;
            () = lost => {
                turn_cancel.cancel();
                let _ = run.await;
                Ok(DrivenTurnEnd::SidecarLost)
            }
            outcome = &mut run => outcome.map(DrivenTurnEnd::Finished),
        };
        if matches!(end, Ok(DrivenTurnEnd::SidecarLost))
            && let Some(mut lost) = sidecars.take(claim)
            && let Err(error) = lost.handle.terminate().await
        {
            tracing::warn!(
                session = %claim.actor_id,
                %error,
                "lost fenced sidecar did not terminate cleanly"
            );
            return Ok(DrivenTurnEnd::SidecarLostStopFailed(error.to_string()));
        }
        end
    }

    async fn start_fenced_sidecar(
        &self,
        binding: &TurnBinding,
        agent: &AgentSpec,
        claim: ActorClaim,
        source: Option<(String, BundleSourceIdentity)>,
        cancel: &CancellationToken,
    ) -> Result<Option<FencedSidecar>, CoreError> {
        let Some(environment) = self.sidecar_environment.as_ref() else {
            return Ok(None);
        };
        let Some(factory) = environment.factory_for(binding, agent.name.as_str())? else {
            return Ok(None);
        };
        let mut handle = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            started = factory.start(SidecarStart::persistent()) => started?,
        };
        let ready = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(CoreError::Cancelled),
            ready = handle.ready() => ready,
        };
        if let Err(error) = ready {
            let _ = handle.terminate().await;
            return Err(error);
        }
        Ok(Some(FencedSidecar {
            claim,
            agent: agent.name.clone(),
            source,
            tools: handle.tool_bindings(),
            hooks: handle
                .hook_dispatcher()
                .map(crate::engine::bundle_hooks::restricted_sidecar_hooks),
            handle,
        }))
    }
}
