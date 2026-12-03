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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_store::{ExitDrainReport, StoreHealth, WriteQueueConfig};
    use std::num::{NonZeroU16, NonZeroU32};
    use std::time::Duration;

    #[tokio::test]
    async fn fenced_writes_stay_durable_under_bulk_overload() {
        let session = SessionId::new();
        let dir = std::env::temp_dir().join(format!("hya-fenced-overload-{session}"));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("test.db");
        let path = db.to_str().unwrap();
        const MAX_OPS: u16 = 8;
        const MAX_BYTES: u32 = 8 * 4096;
        let store = SessionStore::connect_with_write_queue_config(
            path,
            WriteQueueConfig {
                max_queue_ops: NonZeroU16::new(MAX_OPS).unwrap(),
                max_queue_bytes: NonZeroU32::new(MAX_BYTES).unwrap(),
            },
        )
        .await
        .unwrap();
        let viewer = SessionStore::connect_read_only(path).await.unwrap();
        let owner = OwnerRunId::new();
        let lease = store
            .acquire_bundle_claim(
                hya_proto::SESSION_FENCE_CLAIMS,
                &session.to_string(),
                &owner_to_string(owner),
                None,
                None,
            )
            .await
            .unwrap();
        let claim = ActorClaim {
            actor_id: session,
            owner_run_id: owner,
            epoch: hya_proto::ActorEpoch::from_storage(lease.epoch),
        };

        const ROUNDS: usize = 12;
        let title = || Event::SessionTitled {
            session,
            title: "bulk".repeat(1024),
        };
        let bulk = futures::future::join_all((0..3 * MAX_OPS).map(|_| async {
            for _ in 0..ROUNDS {
                let envelopes = store.append_events(session, vec![title()]).await.unwrap();
                let metrics = store.write_queue_metrics().unwrap();
                assert!(!metrics.degraded);
                assert!(metrics.depth <= MAX_OPS.into());
                assert!(metrics.queued_bytes <= MAX_BYTES as usize);
                let rows = viewer
                    .replay_page(session, envelopes[0].seq.0 - 1, 1)
                    .await
                    .unwrap();
                assert_eq!(rows.first().map(|env| env.seq), Some(envelopes[0].seq));
            }
        }));
        let fenced = async {
            for _ in 0..ROUNDS {
                let envelopes = store
                    .commit_fenced(&claim, session, vec![title()])
                    .await
                    .unwrap();
                let rows = viewer
                    .replay_page(session, envelopes[0].seq.0 - 1, 1)
                    .await
                    .unwrap();
                assert_eq!(rows.first().map(|env| env.seq), Some(envelopes[0].seq));
            }
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(bulk, fenced);
        })
        .await
        .unwrap();
        assert_eq!(store.health(), StoreHealth::Healthy);
        assert_eq!(
            store.drain_for_exit(Duration::ZERO).await,
            ExitDrainReport::Clean
        );
        assert_eq!(
            viewer.replay(session).await.unwrap().len(),
            (3 * usize::from(MAX_OPS) + 1) * ROUNDS
        );
        drop((store, viewer));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
