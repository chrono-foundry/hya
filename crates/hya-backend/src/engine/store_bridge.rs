//! Fenced appends over `hya-store` v2: a session's exclusive writer holds an
//! [`ActorClaim`] in the `hya/session-fence` claim namespace, and every append
//! it makes commits only while that claim is current.

use std::collections::{BTreeMap, HashSet};

use crate::store::{
    BundleClaim, FileBlob, GuardedAppend, SessionStore, StoreError, StoreTransaction,
    append_event_in_transaction,
};
use hya_native_v3_wire::domain::{ActorClaim, Envelope, Event, OwnerRunId, SessionId, now_millis};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::core_kernel::CoreError;

pub(crate) fn claim_to_bundle(claim: &ActorClaim) -> BundleClaim {
    BundleClaim {
        bundle: hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.to_owned(),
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

/// One result's blobs, outcome events, and any events staged with the result.
pub struct ToolResultBatch {
    /// Original file contents keyed by hash in the source session.
    pub blobs: Vec<FileBlob>,
    /// Outcome and file events for the source session.
    pub events: Vec<Event>,
    /// Events staged with this result, each naming its own target session.
    pub staged: Vec<Event>,
}

/// Durable and fenced append operations on [`SessionStore`].
#[allow(async_fn_in_trait)]
pub trait SessionStoreExt {
    /// Commit all results in one transaction, optionally fenced by the actor claim.
    /// Each result's events are followed by its staged events on their own sessions.
    /// Fenced, staged, and audited results wait for SQLite commit. Others use
    /// the normal append queue acknowledgment policy.
    async fn commit_tool_results(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        results: Vec<ToolResultBatch>,
    ) -> Result<Vec<Envelope>, CoreError>;

    /// Own the queue submission and its acknowledgment callback together.
    /// The task continues through publication if its caller is dropped.
    async fn commit_tool_results_then<F: Future<Output = ()> + Send + 'static>(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        results: Vec<ToolResultBatch>,
        publish: impl FnOnce(Vec<Envelope>) -> F + Send + 'static,
    ) -> Result<(), CoreError>;

    /// Append events and wait for SQLite commit under an optional actor claim.
    async fn commit_durable(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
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
    async fn commit_tool_results(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        results: Vec<ToolResultBatch>,
    ) -> Result<Vec<Envelope>, CoreError> {
        let durable = claim.is_some()
            || results.iter().any(|result| {
                !result.staged.is_empty()
                    || result.events.iter().any(|event| {
                        matches!(
                            event,
                            Event::PermissionBatchDecided { .. }
                                | Event::ToolResult {
                                    authorization: Some(_),
                                    ..
                                }
                                | Event::ToolError {
                                    authorization: Some(_),
                                    ..
                                }
                        )
                    })
            });
        let (blobs, events) = tool_result_events(claim, session, results)?;
        if durable {
            append_durably(self, claim, session, blobs, events).await
        } else {
            Ok(self
                .append_events_batch_with_blobs(session, blobs, events)
                .await?)
        }
    }

    async fn commit_tool_results_then<F: Future<Output = ()> + Send + 'static>(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        results: Vec<ToolResultBatch>,
        publish: impl FnOnce(Vec<Envelope>) -> F + Send + 'static,
    ) -> Result<(), CoreError> {
        let store = self.clone();
        let claim = claim.copied();
        tokio::spawn(async move {
            let envelopes = store
                .commit_tool_results(claim.as_ref(), session, results)
                .await?;
            publish(envelopes).await;
            Ok(())
        })
        .await
        .map_err(|error| {
            crate::tool::ToolError::Other(format!("tool result publication task failed: {error}"))
        })?
    }

    async fn commit_durable(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError> {
        validate_fenced_events(claim, session, &events)?;
        let events = events.into_iter().map(|event| (session, event)).collect();
        append_durably(self, claim, session, Vec::new(), events).await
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
        self.commit_durable(Some(claim), session, events).await
    }
}

/// Events to append, each with the session it belongs to.
type SessionEvents = Vec<(SessionId, Event)>;

fn tool_result_events(
    claim: Option<&ActorClaim>,
    session: SessionId,
    results: Vec<ToolResultBatch>,
) -> Result<(Vec<FileBlob>, SessionEvents), CoreError> {
    let mut blobs = Vec::new();
    let mut events = Vec::new();
    let mut seen = HashSet::new();
    let mut observations = BTreeMap::new();
    for ToolResultBatch {
        blobs: prior,
        events: outcome,
        staged,
    } in results
    {
        validate_fenced_events(claim, session, &outcome)?;
        for (hash, content) in prior {
            if seen.insert(hash.clone()) {
                blobs.push((hash, content));
            }
        }
        for event in outcome {
            match event {
                Event::FilesObserved {
                    session: source,
                    external: false,
                    files,
                } if source == session => {
                    observations.extend(files.into_iter().map(|file| (file.path.clone(), file)));
                }
                event => {
                    if matches!(
                        event,
                        Event::FilesObserved { .. }
                            | Event::SessionReverted { .. }
                            | Event::SessionUnreverted { .. }
                    ) {
                        flush_tool_observations(session, &mut observations, &mut events);
                    }
                    events.push((session, event));
                }
            }
        }
        if !staged.is_empty() {
            flush_tool_observations(session, &mut observations, &mut events);
        }
        for event in staged {
            let target = event
                .session()
                .ok_or_else(|| StoreError::BundleClaimData("staged event has no session".into()))?;
            events.push((target, event));
        }
    }
    flush_tool_observations(session, &mut observations, &mut events);
    Ok((blobs, events))
}

fn flush_tool_observations(
    session: SessionId,
    observations: &mut BTreeMap<String, hya_native_v3_wire::domain::event::FileStamp>,
    events: &mut Vec<(SessionId, Event)>,
) {
    if let Some(event) = crate::core_kernel::kernel::file_snapshot::observation(
        session,
        false,
        std::mem::take(observations).into_values().collect(),
    ) {
        events.push((session, event));
    }
}

/// Apply the matching live permission mutation even if the waiting RPC or
/// tool dispatch is cancelled after the SQLite commit was submitted.
pub(crate) async fn commit_permission_change<T: Send + 'static>(
    store: &SessionStore,
    claim: Option<&ActorClaim>,
    session: SessionId,
    events: Vec<Event>,
    on_commit: impl FnOnce(Vec<Envelope>) -> T + Send + 'static,
) -> Result<T, CoreError> {
    let events = events
        .into_iter()
        .map(|event| {
            let target = event
                .session()
                .unwrap_or_else(|| unreachable!("permission event has a session"));
            (target, event)
        })
        .collect();
    let (tx, envelopes) = prepare_durable(store, claim, session, Vec::new(), events).await?;
    let activation = crate::engine::hooks::activation_hook_for(session);
    Ok(tx
        .commit_then(crate::engine::hooks::scope_optional_activation_hooks(
            session,
            activation,
            async move { on_commit(envelopes) },
        ))
        .await?)
}

pub(crate) async fn commit_staged_tool_results<F: Future<Output = ()> + Send + 'static>(
    store: &SessionStore,
    claim: Option<&ActorClaim>,
    session: SessionId,
    results: Vec<ToolResultBatch>,
    cancel: &CancellationToken,
    on_commit: impl FnOnce(Vec<Envelope>) -> F,
) -> Result<(), CoreError> {
    let (blobs, events) = tool_result_events(claim, session, results)?;
    let (tx, envelopes) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(CoreError::Cancelled),
        prepared = prepare_durable(store, claim, session, blobs, events) => prepared?,
    };
    let publish = on_commit(envelopes);
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    Ok(tx.commit_then(publish).await?)
}

fn validate_fenced_events(
    claim: Option<&ActorClaim>,
    session: SessionId,
    events: &[Event],
) -> Result<(), CoreError> {
    if let Some(claim) = claim {
        if claim.actor_id != session {
            return Err(StoreError::BundleClaimData(format!(
                "fenced append claim actor `{}` does not match target session `{session}`",
                claim.actor_id
            ))
            .into());
        }
        if events.iter().any(|event| event.session() != Some(session)) {
            return Err(
                StoreError::BundleClaimData("fenced append event session mismatch".into()).into(),
            );
        }
    }
    Ok(())
}

async fn append_durably(
    store: &SessionStore,
    claim: Option<&ActorClaim>,
    session: SessionId,
    blobs: Vec<FileBlob>,
    events: Vec<(SessionId, Event)>,
) -> Result<Vec<Envelope>, CoreError> {
    let blobs = blobs
        .into_iter()
        .map(|(hash, content)| (session, hash, content))
        .collect();
    let (envelopes, _) = store
        .append_guarded(GuardedAppend {
            fence: claim.map(claim_to_bundle),
            blobs,
            events,
            ..GuardedAppend::default()
        })
        .await?;
    Ok(envelopes)
}

async fn fence_actor_claim(
    tx: &mut StoreTransaction<'_>,
    claim: &ActorClaim,
) -> Result<(), StoreError> {
    SessionStore::fence_bundle_claim_in_tx_at(tx, &claim_to_bundle(claim), now_millis()).await
}

async fn prepare_durable<'a>(
    store: &'a SessionStore,
    claim: Option<&ActorClaim>,
    session: SessionId,
    blobs: Vec<FileBlob>,
    events: Vec<(SessionId, Event)>,
) -> Result<(StoreTransaction<'a>, Vec<Envelope>), CoreError> {
    let mut tx = store.begin_transaction().await?;
    if let Some(claim) = claim {
        fence_actor_claim(&mut tx, claim).await?;
    }
    for (hash, content) in blobs {
        tx.put_file_blob(session, &hash, &content).await?;
    }
    let mut envelopes = Vec::with_capacity(events.len());
    for (target, event) in events {
        envelopes.push(append_event_in_transaction(&mut tx, target, event).await?);
    }
    Ok((tx, envelopes))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::store::{ExitDrainReport, StoreHealth, WriteQueueConfig};
    use std::num::{NonZeroU16, NonZeroU32};
    use std::time::Duration;

    #[test]
    fn tool_batch_folds_observations_and_preserves_staged_order_and_change_attribution() {
        use hya_native_v3_wire::domain::{
            FileChange, FileState, MessageId, ToolCallId, event::FileStamp,
        };

        let session = SessionId::new();
        let message = MessageId::new();
        let calls = [ToolCallId::new(), ToolCallId::new(), ToolCallId::new()];
        let batch = |call, size, stage| ToolResultBatch {
            blobs: vec![("same".into(), vec![1])],
            events: vec![
                Event::FilesChanged {
                    session,
                    message,
                    call: Some(call),
                    files: vec![FileChange {
                        path: "/file".into(),
                        before: FileState::Stored {
                            hash: "same".into(),
                            size: 1,
                        },
                        observed: false,
                    }],
                },
                Event::FilesObserved {
                    session,
                    external: false,
                    files: vec![FileStamp {
                        path: "/file".into(),
                        size: Some(size),
                        mtime_ns: None,
                    }],
                },
            ],
            staged: if stage {
                vec![Event::SessionTitled {
                    session,
                    title: "barrier".into(),
                }]
            } else {
                vec![]
            },
        };

        let (blobs, events) = tool_result_events(
            None,
            session,
            vec![
                batch(calls[0], 1, false),
                batch(calls[1], 2, true),
                batch(calls[2], 3, false),
            ],
        )
        .unwrap();
        assert_eq!(blobs, vec![("same".into(), vec![1])]);
        let events: Vec<_> = events.into_iter().map(|(_, event)| event).collect();
        assert!(matches!(
            events.as_slice(),
            [
                Event::FilesChanged { call: Some(a), .. },
                Event::FilesChanged { call: Some(b), .. },
                Event::FilesObserved { files: before_stage, .. },
                Event::SessionTitled { .. },
                Event::FilesChanged { call: Some(c), .. },
                Event::FilesObserved { files: after_stage, .. },
            ] if [*a, *b, *c] == calls
                && before_stage.len() == 1 && before_stage[0].size == Some(2)
                && after_stage.len() == 1 && after_stage[0].size == Some(3)
        ));
    }

    #[tokio::test]
    async fn multi_result_commit_rolls_back_blobs_and_staged_events_on_failure() {
        let session = SessionId::new();
        let other = SessionId::new();
        let dir = std::env::temp_dir().join(format!("hya-result-rollback-{session}"));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("test.db");
        let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        let seed = Event::SessionTitled {
            session,
            title: "seed".into(),
        };
        assert_eq!(store.append_event(session, &seed).await.unwrap().0.0, 1);
        let first = || ToolResultBatch {
            blobs: vec![("snapshot".into(), b"before".to_vec())],
            events: vec![Event::SessionTitled {
                session,
                title: "first".into(),
            }],
            staged: vec![Event::SessionTitled {
                session: other,
                title: "staged".into(),
            }],
        };
        let second = || ToolResultBatch {
            blobs: Vec::new(),
            events: vec![Event::SessionTitled {
                session,
                title: "second".into(),
            }],
            staged: Vec::new(),
        };
        let mut invalid = second();
        invalid.staged.push(Event::Extension {
            session: other,
            bundle: "".into(),
            kind: "invalid".into(),
            payload: Value::Null,
        });
        assert!(matches!(
            store
                .commit_tool_results(None, session, vec![first(), invalid])
                .await,
            Err(CoreError::Store(StoreError::InvalidEvent(_)))
        ));
        assert_eq!(store.replay(session).await.unwrap().len(), 1);
        let next = store.append_event(session, &seed).await.unwrap().0;
        assert_eq!(next.0, 2);
        assert!(store.replay(other).await.unwrap().is_empty());
        assert_eq!(store.file_blob(session, "snapshot").await.unwrap(), None);

        let committed = store
            .commit_tool_results(None, session, vec![first(), second()])
            .await
            .unwrap();
        assert!(matches!(
            committed.as_slice(),
            [Envelope { event: Event::SessionTitled { title: first, .. }, .. },
             Envelope { event: Event::SessionTitled { session: target, title: staged }, .. },
             Envelope { event: Event::SessionTitled { title: second, .. }, .. }]
            if first == "first" && *target == other && staged == "staged" && second == "second"
        ));
        assert_eq!(
            store
                .file_blob(session, "snapshot")
                .await
                .unwrap()
                .as_deref(),
            Some(&b"before"[..])
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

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
                hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS,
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
            epoch: hya_native_v3_wire::domain::ActorEpoch::from_storage(lease.epoch),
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
                assert!(metrics.depth <= usize::from(MAX_OPS));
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
        assert_eq!(store.write_queue_metrics().unwrap().raw_tx_requests, 0);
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
