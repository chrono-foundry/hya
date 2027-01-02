//! Scope for the headless driver's work between completed turns.
use super::{
    SessionEngine, admission::AdmittedTurn, locks::lock, stream_governor::StepReservation,
    turn_gate::TurnLease,
};
use crate::core_kernel::{CoreError, kernel::round::system_message_events};
use hya_domain::domain::{MessageId, SessionId, TurnId};
use tokio_util::sync::CancellationToken;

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
    pub(super) known_tool: bool,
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
            known_tool: false,
        }
    }
}

impl HeadlessLead<'_> {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
    pub fn known_tool_requested(&self) -> bool {
        self.known_tool
    }

    /// Acquire the next turn before committing its prompt. A different
    /// admission or a stop between the decision and this point wins.
    pub async fn follow_up(&mut self, text: String) -> Result<MessageId, CoreError> {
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
