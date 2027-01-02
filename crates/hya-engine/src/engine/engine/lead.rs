//! Scope for the headless driver's work between completed turns.
use super::{
    SessionEngine, admission::AdmittedTurn, locks::lock, stream_governor::StepReservation,
    turn_gate::TurnLease,
};
use crate::core_kernel::{CoreError, kernel::round::system_message_events};
use crate::modules::{
    Continuation, EndBudget, EndContext, EndSignal, ModuleError, TurnDecision, TurnEndInput,
    answer_tail,
};
use hya_domain::domain::{FinishReason, MessageId, MessageProjection, SessionId, TurnId};
use tokio_util::sync::CancellationToken;

/// Host observations for one completed headless turn. The actual serving
/// route and the known-tool flag come from the engine.
pub struct HeadlessStatus<'a> {
    pub assistant: Option<&'a MessageProjection>,
    pub finish: FinishReason,
    pub signal: EndSignal,
    pub hook_work: bool,
    pub missing_deliverables: bool,
    pub reminders_sent: u32,
    pub ignored: u32,
}

#[derive(Default)]
pub(super) struct LeadState {
    pub(super) known_tool: bool,
    pub(super) last: Option<Served>,
}

// A final round need not report usage. Preserve its actual identity through
// the decision without retaining the turn or consulting a new generation.
pub(super) struct Served {
    pub(super) selection: Continuation,
    pub(super) message: MessageId,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) agent: String,
    pub(super) depth: u32,
}

/// Owns the lead's cancellation and current admission. Holding this value
/// between turns holds no active turn, model permit or message lock.
pub struct HeadlessLead<'e> {
    pub(super) engine: &'e SessionEngine,
    pub(super) session: SessionId,
    run: TurnId,
    pub(super) cancel: CancellationToken,
    pub(super) next: Option<TurnLease>,
    pub(super) prompt: Option<MessageId>,
    pub(super) step: Option<StepReservation>,
    pub(super) state: LeadState,
}

impl SessionEngine {
    pub fn headless_lead(
        &self,
        first: AdmittedTurn,
        caller: &CancellationToken,
    ) -> HeadlessLead<'_> {
        let AdmittedTurn {
            lease,
            prompt,
            step,
        } = first;
        let session = lease.session();
        let run = lease.turn_id();
        let cancel = caller.child_token();
        let mut st = lock(&self.turn_gate.state);
        if st.draining.is_some()
            || !matches!(st.active.get(&session),Some(t) if t.turn_id==run && !t.cancel.is_cancelled())
        {
            cancel.cancel();
        } else {
            st.headless.insert(session, (run, cancel.clone()));
        }
        HeadlessLead {
            engine: self,
            session,
            run,
            cancel,
            next: Some(lease),
            prompt: Some(prompt),
            step,
            state: LeadState::default(),
        }
    }
}

impl HeadlessLead<'_> {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
    pub fn known_tool_requested(&self) -> bool {
        self.state.known_tool
    }

    pub fn check(&self) -> Result<(), CoreError> {
        if self.cancel.is_cancelled() || EndBudget::current().is_none() {
            return Err(CoreError::Cancelled);
        }
        if self
            .revocation()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CoreError::Invalid("continuation grant revoked".into()));
        }
        Ok(())
    }

    fn revocation(&self) -> Option<&CancellationToken> {
        Some(
            &self
                .state
                .last
                .as_ref()?
                .selection
                .policy
                .binding()?
                .revoked,
        )
    }

    /// Waiting for finite jobs is host work and consumes no policy timeout.
    pub async fn revoked(&self) {
        if let Some(token) = self.revocation() {
            token.cancelled().await;
        } else {
            std::future::pending().await
        }
    }

    /// The only alternative to the driver's eligible action is to finish.
    pub async fn after_turn(
        &self,
        status: &HeadlessStatus<'_>,
        running_finite_jobs: bool,
        eligible: TurnDecision,
    ) -> Result<TurnDecision, CoreError> {
        self.check()?;
        let Some(served) = self.state.last.as_ref() else {
            return Ok(eligible);
        };
        let Some(assistant) = status.assistant.filter(|m| m.id == served.message) else {
            return Err(CoreError::Invalid("headless answer superseded".into()));
        };
        let selection = &served.selection;
        let context = EndContext {
            finish: status.finish,
            signal: status.signal,
            budget: EndBudget::current().ok_or(CoreError::Cancelled)?,
            provider: &served.provider,
            model: &served.model,
            agent: &served.agent,
            depth: served.depth,
            answer_tail: if selection.answer_tail {
                answer_tail(&assistant.parts[assistant.last_step_start.unwrap_or(0)..])
            } else {
                None
            },
        };
        let input = TurnEndInput {
            context,
            hook_work: status.hook_work,
            missing_deliverables: status.missing_deliverables,
            running_finite_jobs,
            known_tool_requested: self.state.known_tool,
            reminders_sent: status.reminders_sent,
            ignored: status.ignored,
            allowed: &[eligible, TurnDecision::Finish],
        };
        let policy = &selection.policy;
        let decision = self.engine.decide_module(
            self.session,
            None,
            &self.cancel,
            "continuation",
            policy.binding(),
            policy.after_turn(&input),
            || eligible,
        );
        let action = if let Some(d) = crate::tool::deadline::current() {
            // The driver's deadline ends at Over, including for an injected
            // policy without an independent RPC timeout.
            tokio::time::timeout(d.remaining().saturating_sub(d.grace()), decision)
                .await
                .map_err(|_| CoreError::Cancelled)??
        } else {
            decision.await?
        };
        self.check()?;
        if !input.allowed.contains(&action) {
            return Err(CoreError::Invalid(format!(
                "continuation policy: {}",
                ModuleError::InvalidDecision
            )));
        }
        Ok(action)
    }

    /// Deliver the ready job notices as one follow-up. A stop or revoked
    /// grant before admission leaves them available for the next consumer.
    pub async fn deliver_jobs(&mut self) -> Result<bool, CoreError> {
        self.check()?;
        self.engine
            .job_hub()
            .deliver_notices(self.session, async |text| {
                self.follow_up(text).await.map(|_| ())
            })
            .await
    }

    /// Acquire the next turn before committing its prompt. A different
    /// admission or a stop between the decision and this point wins.
    pub async fn follow_up(&mut self, text: String) -> Result<MessageId, CoreError> {
        self.check()?;
        let lease = self
            .engine
            .turn_gate
            .try_next(self.session, Some(self.run))?;
        let id = MessageId::new();
        let events = system_message_events(self.session, id, text);
        self.engine
            .emit_batch_for_actor(None, self.session, events)
            .await?;
        self.next = Some(lease);
        Ok(id)
    }
}

impl Drop for HeadlessLead<'_> {
    fn drop(&mut self) {
        let mut st = lock(&self.engine.turn_gate.state);
        if st
            .headless
            .get(&self.session)
            .is_some_and(|(id, _)| *id == self.run)
        {
            st.headless.remove(&self.session);
        }
    }
}
