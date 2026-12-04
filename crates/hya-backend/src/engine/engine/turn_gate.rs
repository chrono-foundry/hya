//! Engine-owned single-active-turn invariant.
//!
//! A session is one agent, and an agent runs at most ONE turn at any time.
//! Every path that executes an assistant turn — `run_turn*` (exec, serve,
//! bundle drivers, bundle-driven child turns) and shell turns — first takes
//! the session's [`TurnLease`] from the engine's [`TurnGate`]. A second claim
//! on a busy session is refused with [`CoreError::TurnAlreadyActive`]
//! (non-blocking claims) or waits for the active turn to end (queued
//! `run_turn*` calls). Separate sessions hold separate leases and stream
//! concurrently.
//! A client, `run_turn`, or bundle-driven wake prompt is admitted under the
//! claim of the turn that answers it ([`SessionEngine::admit_turn`] or
//! [`SessionEngine::run_driven_turn_with_admission`]), so no other turn can
//! interleave between prompt admission and execution.
//! A turn that admitted its prompt owns it: a refused turn closes that prompt
//! with an empty assistant start/finish pair without executing or acquiring a
//! lease, and a lease records the ownership so a closer acting for the turn
//! (drain deadline, stop deadline) can do the same.
//!
//! When a lease is released the gate wakes queued `run_turn*` callers.
//!
//! Each active turn also carries an engine-owned cancellation token and an
//! optional [`FinishCause`]. [`TurnGate::cancel`] stops one session's turn
//! with a cause (a user abort); [`TurnGate::begin_drain`] stops every active
//! turn in every session and refuses new claims (graceful process stop).
//! The turn records the cause on its closing `MessageFinished`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::domain::{FinishCause, FinishReason, MessageId, SessionId};
use hya_store::{ProjectionPinGuard, SessionStore};
use hya_tool::host_runtime::TurnStart;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::SessionEngine;
use super::scoped_grants::{GrantLifetime, ScopedGrants};
use crate::core::error::CoreError;
use crate::engine::{EventBus, SessionActivity, SessionActivityObserver};

tokio::task_local! {
    /// Sessions whose turn lease the current task already holds, innermost
    /// last. Lets a nested same-session `run_turn*` fail fast with
    /// [`CoreError::TurnAlreadyActive`] instead of waiting on itself forever.
    static HELD_TURNS: Vec<SessionId>;
}

/// One session's active turn: its lease id, engine-owned cancel token, and
/// the cause recorded when the engine cancelled it.
struct ActiveTurn {
    id: u64,
    holders: usize,
    grant_lifetime: GrantLifetime,
    cancel: CancellationToken,
    cause: Option<FinishCause>,
    message: Option<MessageId>,
    /// `message` answers a prompt this turn admitted.
    answers_prompt: bool,
    message_lock: Arc<tokio::sync::Mutex<()>>,
    /// The catalog/runtime binding pinned for this active turn so child spawns
    /// admitted during the turn inherit the caller's catalog binding even if a
    /// newer catalog is published concurrently.
    binding: Option<crate::engine::TurnBinding>,
    _bundle_work: super::bundle_sessions::BundleWork,
}

#[derive(Default)]
struct GateState {
    active: HashMap<SessionId, ActiveTurn>,
    outcomes: HashMap<SessionId, ObservedOutcomes>,
    /// Set once a drain began: every new claim is refused.
    draining: Option<FinishCause>,
}

struct ObservedOutcomes {
    epoch: u64,
    sender: watch::Sender<Option<TurnOutcome>>,
}

/// Terminal engine outcome and the diagnostic recorded for a failed turn.
#[derive(Clone)]
pub struct TurnOutcome {
    /// The turn's terminal reason.
    pub finish: FinishReason,
    /// Stable diagnostic code for a failed turn.
    pub error_code: String,
    /// Diagnostic text for a failed turn.
    pub error_message: String,
}

impl TurnOutcome {
    /// Convert a run result using the same diagnostics as the durable turn log.
    pub(crate) fn from_result(result: &Result<FinishReason, CoreError>) -> Self {
        let (finish, error_code, error_message) = match result {
            Ok(finish) => (*finish, String::new(), String::new()),
            Err(CoreError::Cancelled) => (FinishReason::Cancelled, String::new(), String::new()),
            Err(error) => (
                FinishReason::Error,
                super::turn_end::error_code(error).to_owned(),
                super::turn_end::error_text(error),
            ),
        };
        Self {
            finish,
            error_code,
            error_message,
        }
    }
}

/// Scoped observation of completed engine turns for a single session.
pub struct TurnOutcomeWatch {
    gate: Arc<TurnGate>,
    session: SessionId,
    outcomes: Option<watch::Receiver<Option<TurnOutcome>>>,
}

impl TurnOutcomeWatch {
    /// Wait for engine leases to settle and return the last observed outcome.
    /// The epoch identifies this idle observation. If no lease reported an
    /// outcome, use the supplied run result.
    pub(crate) async fn wait_settled(
        &self,
        result: &Result<FinishReason, CoreError>,
    ) -> (u64, TurnOutcome) {
        loop {
            let released = self.gate.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            {
                let state = self.gate.state();
                if !state.active.contains_key(&self.session) {
                    let latest = self.outcomes.as_ref().and_then(|outcomes| {
                        outcomes.has_changed().ok().filter(|changed| *changed)?;
                        outcomes.borrow().clone()
                    });
                    return (
                        state.outcomes[&self.session].epoch,
                        latest.unwrap_or_else(|| TurnOutcome::from_result(result)),
                    );
                }
            }
            released.await;
        }
    }

    /// Verify that the session is still idle at the observed epoch.
    pub(crate) fn still_settled(&self, epoch: u64) -> bool {
        let state = self.gate.state();
        !state.active.contains_key(&self.session) && state.outcomes[&self.session].epoch == epoch
    }
}

impl Drop for TurnOutcomeWatch {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        drop(self.outcomes.take());
        if state
            .outcomes
            .get(&self.session)
            .is_some_and(|outcomes| outcomes.sender.receiver_count() == 0)
        {
            state.outcomes.remove(&self.session);
        }
    }
}

/// Per-engine registry of the one active turn per session.
pub(crate) struct TurnGate {
    pub(super) bundle_sessions: Arc<super::bundle_sessions::BundleSessions>,
    state: Mutex<GateState>,
    store: SessionStore,
    grants: Arc<ScopedGrants>,
    bus: EventBus,
    next_id: AtomicU64,
    released: Notify,
}

impl TurnGate {
    pub fn new(store: SessionStore, grants: Arc<ScopedGrants>, bus: EventBus) -> Self {
        Self {
            bundle_sessions: Arc::default(),
            state: Mutex::default(),
            store,
            grants,
            bus,
            next_id: AtomicU64::default(),
            released: Notify::new(),
        }
    }

    pub(crate) fn observe_activity(&self, observer: &Arc<SessionActivityObserver>) {
        let state = self.state();
        self.bus.observe_activity(observer);
        for &session in state.active.keys() {
            observer(SessionActivity::Turn(session, true));
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Claim `session` now, or report that its turn is already active.
    /// A draining gate refuses every claim with
    /// [`CoreError::Cancelled`].
    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        session: SessionId,
    ) -> Result<TurnLease, CoreError> {
        let mut state = self.state();
        if state.draining.is_some() {
            return Err(CoreError::Cancelled);
        }
        if state.active.contains_key(&session) {
            return Err(CoreError::TurnAlreadyActive { session });
        }
        if self.store.projection_cache_under_pressure() {
            return Err(hya_tool::ToolError::Overloaded(
                "pinned projections reached the cache memory high-water mark".into(),
            )
            .into());
        }
        let projection_pin = self.store.pin_projection(session);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // A release cannot follow an idle snapshot without a new acquisition.
        if let Some(outcomes) = state.outcomes.get_mut(&session) {
            outcomes.epoch = outcomes.epoch.wrapping_add(1);
        }
        state.active.insert(
            session,
            ActiveTurn {
                id,
                holders: 1,
                grant_lifetime: self.grants.lifetime(session),
                cancel: CancellationToken::new(),
                cause: None,
                message: None,
                answers_prompt: false,
                message_lock: Arc::default(),
                binding: None,
                _bundle_work: self.bundle_sessions.start(session, true),
            },
        );
        self.bus
            .publish_activity(SessionActivity::Turn(session, true));
        Ok(TurnLease {
            gate: Arc::clone(self),
            session,
            id,
            _projection_pin: projection_pin,
        })
    }

    /// Claim `session`, queueing behind its active turn. `Ok(None)` when
    /// `cancel` fires first or the gate starts draining; a nested claim by the
    /// task that already holds the lease is refused rather than deadlocking.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        session: SessionId,
        cancel: &CancellationToken,
    ) -> Result<Option<TurnLease>, CoreError> {
        if HELD_TURNS
            .try_with(|held| held.contains(&session))
            .unwrap_or(false)
        {
            return Err(CoreError::TurnAlreadyActive { session });
        }
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            match self.try_acquire(session) {
                Ok(lease) => return Ok(Some(lease)),
                Err(CoreError::TurnAlreadyActive { .. }) => {}
                Err(CoreError::Cancelled) => return Ok(None),
                Err(error) => return Err(error),
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(None),
                () = &mut released => {}
            }
        }
    }

    pub(super) fn grant_turn(
        &self,
        session: SessionId,
        guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> Option<(MessageId, std::sync::Weak<()>)> {
        let state = self.state();
        let turn = state.active.get(&session)?;
        let held = tokio::sync::OwnedMutexGuard::mutex(guard);
        Arc::ptr_eq(&turn.message_lock, held).then_some((turn.message?, turn.grant_lifetime.weak()))
    }

    pub(crate) fn is_active(&self, session: SessionId) -> bool {
        self.state().active.contains_key(&session)
    }

    /// Sessions that currently hold a turn.
    pub(crate) fn active_sessions(&self) -> Vec<SessionId> {
        self.state().active.keys().copied().collect()
    }

    pub(crate) fn active_leases(&self) -> Vec<(SessionId, u64)> {
        self.state()
            .active
            .iter()
            .map(|(&session, turn)| (session, turn.id))
            .collect()
    }

    pub(crate) fn cancel_lease(&self, session: SessionId, id: u64, cause: FinishCause) -> bool {
        self.cancel_where(session, cause, |turn| turn.id == id)
    }

    /// Cancel `session`'s active turn, recording `cause` unless one is
    /// already recorded. `false` when the session has no active turn.
    pub(crate) fn cancel(&self, session: SessionId, cause: FinishCause) -> bool {
        self.cancel_matching(session, cause, None)
    }

    pub(crate) fn cancel_matching(
        &self,
        session: SessionId,
        cause: FinishCause,
        message: Option<MessageId>,
    ) -> bool {
        self.cancel_where(session, cause, |turn| {
            message.is_none() || turn.message == message
        })
    }

    fn cancel_where(
        &self,
        session: SessionId,
        cause: FinishCause,
        matches: impl FnOnce(&ActiveTurn) -> bool,
    ) -> bool {
        let token = {
            let mut state = self.state();
            let Some(turn) = state.active.get_mut(&session) else {
                return false;
            };
            if !matches(turn) {
                return false;
            }
            turn.cause.get_or_insert(cause);
            turn.cancel.clone()
        };
        token.cancel();
        true
    }

    /// The cause recorded when the engine cancelled `session`'s active turn.
    pub(crate) fn cancel_cause(&self, session: SessionId) -> Option<FinishCause> {
        self.state()
            .active
            .get(&session)
            .and_then(|turn| turn.cause)
    }

    pub(crate) fn message(&self, session: SessionId) -> Option<MessageId> {
        self.state()
            .active
            .get(&session)
            .and_then(|turn| turn.message)
    }

    /// Whether `message` is the active turn's answer to a prompt that turn
    /// admitted: only then may a closer emit a start for it.
    pub(crate) fn answers_prompt(&self, session: SessionId, message: MessageId) -> bool {
        self.state()
            .active
            .get(&session)
            .is_some_and(|turn| turn.message == Some(message) && turn.answers_prompt)
    }

    /// Serialize assistant start with deadline-driven terminalization.
    pub(crate) async fn message_guard(
        &self,
        session: SessionId,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = self
            .state()
            .active
            .get(&session)
            .map(|turn| turn.message_lock.clone());
        match lock {
            Some(lock) => Some(lock.lock_owned().await),
            None => None,
        }
    }

    /// Start draining: refuse every new claim and cancel every active turn
    /// with `cause`. Returns the sessions whose turns were cancelled.
    /// Idempotent; the first drain's cause wins.
    pub(crate) fn begin_drain(&self, cause: FinishCause) -> Vec<SessionId> {
        let (sessions, tokens) = {
            let mut state = self.state();
            state.draining.get_or_insert(cause);
            let mut sessions = Vec::with_capacity(state.active.len());
            let mut tokens = Vec::with_capacity(state.active.len());
            for (session, turn) in &mut state.active {
                turn.cause.get_or_insert(cause);
                sessions.push(*session);
                tokens.push(turn.cancel.clone());
            }
            (sessions, tokens)
        };
        for token in tokens {
            token.cancel();
        }
        // Queued claims re-check and observe the drain.
        self.released.notify_waiters();
        sessions
    }

    /// Whether a drain has begun.
    pub(crate) fn draining(&self) -> Option<FinishCause> {
        self.state().draining
    }

    /// Wait until no session holds a turn, up to `deadline`. `true` when the
    /// gate went idle in time.
    pub(crate) async fn wait_idle(&self, deadline: tokio::time::Instant) -> bool {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.state().active.is_empty() {
                return true;
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                return self.state().active.is_empty();
            }
        }
    }

    /// Wait until `session` holds no turn, up to `deadline`. `true` when its
    /// turn (if any) ended in time.
    pub(crate) async fn wait_released(
        &self,
        session: SessionId,
        deadline: tokio::time::Instant,
    ) -> bool {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self.state().active.contains_key(&session) {
                return true;
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                return !self.state().active.contains_key(&session);
            }
        }
    }

    /// Bind the turn's effective cancel token: a child of the caller's token
    /// that the engine can also cancel. A cancel or drain that raced ahead of
    /// the binding (including after recording its cause under the lock and
    /// before signalling the previous token) is carried over atomically.
    fn bind_cancel(
        &self,
        session: SessionId,
        id: u64,
        caller: &CancellationToken,
    ) -> CancellationToken {
        let token = caller.child_token();
        let should_cancel = {
            let mut state = self.state();
            let draining = state.draining;
            if let Some(turn) = state.active.get_mut(&session)
                && turn.id == id
            {
                if let Some(cause) = draining {
                    turn.cause.get_or_insert(cause);
                }
                let should_cancel =
                    turn.cancel.is_cancelled() || turn.cause.is_some() || draining.is_some();
                turn.cancel = token.clone();
                should_cancel
            } else {
                false
            }
        };
        if should_cancel {
            token.cancel();
        }
        token
    }

    /// Keep admission closed until an in-flight shell records its file changes.
    pub(super) fn hold(
        self: &Arc<Self>,
        session: SessionId,
        message: MessageId,
    ) -> Option<TurnHold> {
        let mut state = self.state();
        let turn = state.active.get_mut(&session)?;
        if turn.message != Some(message) {
            return None;
        }
        turn.holders += 1;
        Some(TurnHold {
            gate: self.clone(),
            session,
            id: turn.id,
        })
    }

    fn release(&self, session: SessionId, id: u64) {
        {
            let mut state = self.state();
            let Some(turn) = state.active.get_mut(&session).filter(|turn| turn.id == id) else {
                return;
            };
            turn.holders -= 1;
            if turn.holders != 0 {
                return;
            }
            state.active.remove(&session);
            self.bus
                .publish_activity(SessionActivity::Turn(session, false));
        }
        self.released.notify_waiters();
    }
}

pub(super) struct TurnHold {
    gate: Arc<TurnGate>,
    session: SessionId,
    id: u64,
}

impl Drop for TurnHold {
    fn drop(&mut self) {
        self.gate.release(self.session, self.id);
    }
}

/// Proof that the holder owns `session`'s one active turn. Dropping it ends
/// the turn for admission purposes and delivers queued wakes.
#[must_use = "dropping the lease immediately ends the turn claim"]
pub struct TurnLease {
    gate: Arc<TurnGate>,
    session: SessionId,
    id: u64,
    _projection_pin: ProjectionPinGuard,
}

impl TurnLease {
    pub(crate) fn record_outcome(&self, result: &Result<FinishReason, CoreError>) {
        if let Some(outcomes) = self.gate.state().outcomes.get(&self.session) {
            outcomes
                .sender
                .send_replace(Some(TurnOutcome::from_result(result)));
        }
    }

    /// Register the message before fallible preparation, so a drain can close
    /// this turn even if preparation or sidecar cleanup misses its deadline.
    /// `answers_prompt`: the turn admitted the prompt `message` answers.
    pub(crate) fn set_message(&self, message: MessageId, answers_prompt: bool) {
        let mut state = self.gate.state();
        if let Some(turn) = state.active.get_mut(&self.session)
            && turn.id == self.id
        {
            turn.message = Some(message);
            turn.answers_prompt = answers_prompt;
        }
    }

    /// Pin the turn's resolved [`crate::engine::TurnBinding`] on the active lease.
    pub(crate) fn set_binding(&self, binding: crate::engine::TurnBinding) {
        let mut state = self.gate.state();
        if let Some(turn) = state.active.get_mut(&self.session)
            && turn.id == self.id
        {
            turn.binding = Some(binding);
        }
    }

    /// The session this lease owns.
    #[must_use]
    pub(crate) fn session(&self) -> SessionId {
        self.session
    }

    /// The turn's effective cancel token: fires when `caller` fires or when
    /// the engine cancels this turn (user abort, drain).
    pub(crate) fn bind_cancel(&self, caller: &CancellationToken) -> CancellationToken {
        self.gate.bind_cancel(self.session, self.id, caller)
    }
}

impl std::fmt::Debug for TurnLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnLease")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.gate.release(self.session, self.id);
    }
}

/// A prompt admitted under its session's turn claim
/// ([`SessionEngine::admit_turn`]); the turn that runs on the claim answers
/// it however it ends.
#[must_use = "dropping an admitted turn ends its claim and leaves its prompt unanswered"]
#[derive(Debug)]
pub struct AdmittedTurn {
    pub(crate) lease: TurnLease,
    pub(crate) prompt: MessageId,
    pub(crate) step: Option<super::stream_governor::StepReservation>,
}

impl AdmittedTurn {
    /// Let the turn's first step use `step`, reserved before admission.
    pub(crate) fn with_step(mut self, step: super::stream_governor::StepReservation) -> Self {
        self.step = Some(step);
        self
    }

    /// The admitted prompt.
    #[must_use]
    pub(crate) fn prompt(&self) -> MessageId {
        self.prompt
    }

    /// The claim and the prompt, for a turn that decides itself whether it
    /// answers the prompt ([`crate::engine::DrivenTurn`]).
    pub(crate) fn into_parts(self) -> (TurnLease, MessageId) {
        (self.lease, self.prompt)
    }
}

/// Run `future` with `session` recorded as held by the current task.
pub(crate) async fn scope_held_turn<F: std::future::Future>(
    session: SessionId,
    future: F,
) -> F::Output {
    let mut held = HELD_TURNS.try_with(Clone::clone).unwrap_or_default();
    held.push(session);
    HELD_TURNS.scope(held, future).await
}

pub(super) fn held_session() -> Option<SessionId> {
    HELD_TURNS
        .try_with(|held| held.last().copied())
        .ok()
        .flatten()
}

impl SessionEngine {
    /// Observe engine outcomes from leases on this session until the handle is dropped.
    pub(crate) fn watch_turn_outcomes(&self, session: SessionId) -> TurnOutcomeWatch {
        let outcomes = self
            .turn_gate
            .state()
            .outcomes
            .entry(session)
            .or_insert_with(|| ObservedOutcomes {
                epoch: 0,
                sender: watch::channel(None).0,
            })
            .sender
            .subscribe();
        TurnOutcomeWatch {
            gate: self.turn_gate.clone(),
            session,
            outcomes: Some(outcomes),
        }
    }

    /// Claim `session`'s single active turn without waiting.
    ///
    /// A session runs at most one turn at a time; every turn path holds this
    /// lease for the whole turn. Dropping the lease releases the claim.
    ///
    /// # Errors
    /// [`CoreError::TurnAlreadyActive`] when the session already has a turn.
    pub fn try_begin_turn(&self, session: SessionId) -> Result<TurnLease, CoreError> {
        self.turn_gate.try_acquire(session)
    }

    /// Claim a session turn and resolve its lineage before counting activity.
    ///
    /// # Errors
    /// Returns lineage lookup errors or the same errors as [Self::try_begin_turn].
    pub async fn try_begin_session_turn(&self, session: SessionId) -> Result<TurnLease, CoreError> {
        self.bundle_root(session).await?;
        self.try_begin_turn(session)
    }

    /// Whether `session` currently has an active turn.
    #[must_use]
    pub fn turn_active(&self, session: SessionId) -> bool {
        self.turn_gate.is_active(session)
    }

    /// Identity of the live turn lease for a session, if one exists.
    #[must_use]
    pub(crate) fn active_turn_identity(&self, session: SessionId) -> Option<u64> {
        self.turn_gate
            .state()
            .active
            .get(&session)
            .map(|turn| turn.id)
    }

    /// The [`crate::engine::TurnBinding`] pinned by `session`'s active turn, if any.
    #[must_use]
    pub(crate) fn active_turn_binding(
        &self,
        session: SessionId,
    ) -> Option<crate::engine::TurnBinding> {
        self.turn_gate
            .state()
            .active
            .get(&session)
            .and_then(|turn| turn.binding.clone())
    }

    /// Claim `session`'s turn, queueing behind an active one. `Ok(None)` when
    /// `cancel` fires while waiting.
    ///
    /// # Errors
    /// Returns lineage lookup or turn admission errors.
    pub async fn begin_turn(
        &self,
        session: SessionId,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Option<TurnLease>, CoreError> {
        self.bundle_root(session).await?;
        self.turn_gate.acquire(session, cancel).await
    }

    /// Claim `session`'s turn, then run `admit` under the claim: the one way
    /// a prompt is admitted for the turn that answers it. No other turn (a
    /// resident wake) can start between the prompt's append and its turn, so
    /// none answers the prompt first and leaves the prompt's own turn a round
    /// on the same history.
    ///
    /// `start` queues the claim behind an active turn ([`TurnStart::Always`])
    /// or refuses a busy session ([`TurnStart::IfIdle`]). `admit` returns the
    /// prompt it admitted. `Ok(None)`: `cancel` fired or a drain began while
    /// the claim queued, or `admit` admitted nothing; nothing is held. A
    /// claim taken after `cancel` fired is cancelled with `user_cancel`.
    ///
    /// # Errors
    /// [`CoreError::TurnAlreadyActive`] for `IfIdle` on a busy session,
    /// [`CoreError::Cancelled`] for `IfIdle` while draining, or `admit`'s.
    pub async fn admit_turn<E: From<CoreError>>(
        &self,
        session: SessionId,
        start: TurnStart,
        cancel: &tokio_util::sync::CancellationToken,
        admit: impl std::future::Future<Output = Result<Option<MessageId>, E>>,
    ) -> Result<Option<AdmittedTurn>, E> {
        self.bundle_root(session).await?;
        let lease = match start {
            TurnStart::Always => match self.begin_turn(session, cancel).await? {
                Some(lease) => lease,
                None => return Ok(None),
            },
            TurnStart::IfIdle => self.try_begin_turn(session)?,
        };
        // A cancel before the claim found no turn to record its cause on;
        // record it now so a drain during admission cannot make it `Shutdown`.
        if cancel.is_cancelled() {
            self.turn_gate.cancel(session, FinishCause::UserCancel);
        }
        self.prepare_turn_runtime(&lease).await?;
        Ok(admit.await?.map(|prompt| AdmittedTurn {
            lease,
            prompt,
            step: None,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn turn_admission_reopens_when_projection_pin_is_released() {
        use hya_native_v3_wire::domain::Event;
        use std::num::NonZeroUsize;

        let store = SessionStore::connect_memory()
            .await
            .expect("store")
            .with_projection_cache_budget(NonZeroUsize::new(4096).expect("budget"));
        let gate = Arc::new(TurnGate::new(
            store.clone(),
            Arc::default(),
            EventBus::default(),
        ));
        let active = SessionId::new();
        let next = SessionId::new();
        let lease = gate.try_acquire(active).expect("first turn");
        store
            .append_event(
                active,
                &Event::SessionTitled {
                    session: active,
                    title: "x".repeat(8192),
                },
            )
            .await
            .expect("append title");
        store
            .read_projection_shared(active)
            .await
            .expect("fold oversized active session");

        assert!(matches!(
            gate.try_acquire(next),
            Err(CoreError::Tool(error)) if matches!(&*error, hya_tool::ToolError::Overloaded(_))
        ));
        assert!(store.projection_cache_bytes() <= 4096);
        drop(lease);
        assert!(gate.try_acquire(next).is_ok());
    }

    /// C3: When `cancel()` or `begin_drain()` records a cause under the gate
    /// lock and drops the lock before signalling the old token, a concurrent
    /// `bind_cancel` that wins the lock in between MUST still observe the
    /// recorded cause / drain and return an already-cancelled token.
    #[tokio::test]
    async fn bind_cancel_honors_recorded_cause_and_drain_before_old_token_fires() {
        let gate = Arc::new(TurnGate::new(
            SessionStore::connect_memory().await.expect("store"),
            Arc::default(),
            EventBus::default(),
        ));
        let session = SessionId::new();
        let lease = gate.try_acquire(session).expect("acquire");

        // Simulate `cancel()` having recorded `cause` under the lock and
        // released the lock BEFORE calling `old_token.cancel()`.
        {
            let mut state = gate.state();
            let turn = state.active.get_mut(&session).expect("active");
            turn.cause = Some(FinishCause::UserCancel);
            assert!(!turn.cancel.is_cancelled());
        }
        let rebound = lease.bind_cancel(&CancellationToken::new());
        assert!(
            rebound.is_cancelled(),
            "bind_cancel must observe recorded cancel cause atomically"
        );
        drop(lease);

        // Same check for `begin_drain()` recording `draining` before token fire.
        let session2 = SessionId::new();
        let lease2 = gate.try_acquire(session2).expect("acquire2");
        {
            let mut state = gate.state();
            state.draining = Some(FinishCause::Shutdown);
            assert!(!state.active[&session2].cancel.is_cancelled());
        }
        let rebound2 = lease2.bind_cancel(&CancellationToken::new());
        assert!(
            rebound2.is_cancelled(),
            "bind_cancel must observe draining state atomically"
        );
        assert_eq!(gate.cancel_cause(session2), Some(FinishCause::Shutdown));
    }
}
