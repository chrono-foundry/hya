//! Fenced appends over `hya-store` v2: a session's exclusive writer holds an
//! [`ActorClaim`] in the `hya/session-fence` claim namespace, and every append
//! it makes commits only while that claim is current.

use hya_proto::{ActorClaim, Envelope, Event, OwnerRunId, SessionId, now_millis};
use hya_store::{
    BundleClaim, SessionStore, StoreError, StoreTransaction, append_event_in_transaction,
};
use serde_json::Value;

use crate::error::CoreError;

fn claim_to_bundle(claim: &ActorClaim) -> BundleClaim {
    BundleClaim {
        bundle: hya_proto::SESSION_FENCE_CLAIMS.to_owned(),
        claim_key: claim.actor_id.to_string(),
        owner: owner_to_string(claim.owner_run_id),
        epoch: claim.epoch.get(),
        expires_at: None,
        metadata: Value::Null,
        acquired_at: 0,
        updated_at: 0,
    }
}

fn owner_to_string(owner: OwnerRunId) -> String {
    owner.as_uuid().to_string()
}

pub(crate) async fn fence_actor_claim(
    tx: &mut StoreTransaction<'_>,
    claim: &ActorClaim,
) -> Result<(), StoreError> {
    SessionStore::fence_bundle_claim_in_tx_at(tx, &claim_to_bundle(claim), now_millis()).await
}

/// Fenced append operations on [`SessionStore`].
#[allow(async_fn_in_trait)]
pub trait SessionStoreExt {
    /// Append a tool result's events on `session` and the events staged with
    /// it (each on its own session) in one transaction, fenced by `claim`.
    async fn commit_tool_result_with_staged(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
        staged: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError>;

    /// Fail unless `claim` is the current fence of its session.
    async fn validate_actor_claim(&self, claim: &ActorClaim) -> Result<(), CoreError>;

    /// Release `claim`; a superseded claim is left alone.
    async fn release_claim(&self, claim: &ActorClaim) -> Result<(), CoreError>;

    /// Append `events` on `session` only while `claim` is current.
    async fn commit_fenced(
        &self,
        claim: &ActorClaim,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError>;
}

impl SessionStoreExt for SessionStore {
    async fn commit_tool_result_with_staged(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
        staged: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError> {
        let mut batch: Vec<(SessionId, Event)> =
            events.into_iter().map(|ev| (session, ev)).collect();
        for event in staged {
            let target = event.session().ok_or_else(|| {
                CoreError::Store(StoreError::BundleClaimData(
                    "staged event has no session".into(),
                ))
            })?;
            batch.push((target, event));
        }
        let Some(claim) = claim else {
            return Ok(self.append_events_batch(batch).await?);
        };
        let mut tx = self.begin_transaction().await?;
        fence_actor_claim(&mut tx, claim).await?;
        let mut envelopes = Vec::with_capacity(batch.len());
        for (target, event) in batch {
            envelopes.push(append_event_in_transaction(&mut tx, target, event).await?);
        }
        tx.commit().await?;
        Ok(envelopes)
    }

    async fn validate_actor_claim(&self, claim: &ActorClaim) -> Result<(), CoreError> {
        Ok(self.validate_bundle_claim(&claim_to_bundle(claim)).await?)
    }

    async fn release_claim(&self, claim: &ActorClaim) -> Result<(), CoreError> {
        Ok(self.release_bundle_claim(&claim_to_bundle(claim)).await?)
    }

    async fn commit_fenced(
        &self,
        claim: &ActorClaim,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError> {
        if claim.actor_id != session {
            return Err(CoreError::Store(StoreError::BundleClaimData(format!(
                "fenced append claim actor `{}` does not match target session `{session}`",
                claim.actor_id
            ))));
        }
        if events.iter().any(|event| event.session() != Some(session)) {
            return Err(CoreError::Store(StoreError::BundleClaimData(
                "fenced append event session mismatch".to_string(),
            )));
        }
        let mut tx = self.begin_transaction().await?;
        fence_actor_claim(&mut tx, claim).await?;
        let mut envelopes = Vec::with_capacity(events.len());
        for event in events {
            envelopes.push(append_event_in_transaction(&mut tx, session, event).await?);
        }
        tx.commit().await?;
        Ok(envelopes)
    }
}
