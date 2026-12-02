use async_trait::async_trait;
use hya_proto::{ActorClaim, Event, SessionId};

use super::SessionEngine;
use crate::error::CoreError;
use crate::kernel::Emit;
use crate::store_bridge::SessionStoreExt as _;

/// [`Emit`] for one turn's writer: appends under its actor claim.
pub(super) struct TurnEmit<'a> {
    pub(super) engine: &'a SessionEngine,
    pub(super) actor_claim: Option<&'a ActorClaim>,
}

#[async_trait]
impl Emit for TurnEmit<'_> {
    async fn emit(&self, session: SessionId, events: Vec<Event>) -> Result<(), CoreError> {
        self.engine
            .emit_batch_for_actor(self.actor_claim, session, events)
            .await
    }

    async fn emit_before_tools(
        &self,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<(), CoreError> {
        let envelopes = self
            .engine
            .store
            .commit_durable(self.actor_claim, session, events)
            .await?;
        self.engine.emit_committed(envelopes).await;
        Ok(())
    }

    fn live(&self, event: Event) {
        self.engine.publish_live(event);
    }
}
