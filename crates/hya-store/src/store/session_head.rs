//! Durable cache of projections without their messages.
//!
//! A list row needs the fold of a session but none of its messages, and a fold
//! costs as much as the session is long. `session_head` keeps that small part.
//! Like `projection_snapshot`, it is a pure cache of the event log: a row
//! counts only for the running reducers and the last event of its session.

use std::sync::{Arc, PoisonError};

use hya_domain::domain::{PROJECTION_REDUCER_VERSION, Projection, Role, SessionId};
use hya_session::store::reducer::Registry;
use sqlx::SqlitePool;

use crate::store::error::sqlite;

use crate::store::{SessionStore, StoreError};

impl SessionStore {
    /// [`SessionStore::read_projection_shared`] for callers that read neither
    /// messages nor file stamps: both are empty when the cache has the session.
    pub async fn read_session_head(
        &self,
        session: SessionId,
    ) -> Result<Arc<Projection>, StoreError> {
        if let Some(head) = self.stored_head(session).await {
            return Ok(head);
        }
        let mut base = self.cached_base(session).await?;
        let projection = self.projections.render_async(session, &mut base).await?;
        if base.rendered_clean && !base.degraded {
            self.store_head(session, &projection, &base.registry)?;
        }
        Ok(projection)
    }

    /// [`SessionStore::read_projection_core`] with the same omissions, so that
    /// a bundle that cannot render its state does not fail the caller.
    pub async fn read_session_head_core(
        &self,
        session: SessionId,
    ) -> Result<Arc<Projection>, StoreError> {
        match self.stored_head(session).await {
            Some(head) => Ok(head),
            None => self.read_projection_core(session).await,
        }
    }

    async fn stored_head(&self, session: SessionId) -> Option<Arc<Projection>> {
        let on_disk = (self.write_queue.is_some() || self.read_only)
            && !self.handoff.is_delegated()
            && self.projections.get(session).is_none()
            && !self
                .write_queue
                .as_ref()
                .is_some_and(|queue| queue.has_queued_event(session));
        if !on_disk {
            return None;
        }
        let registry = self.projections.registry_for(session);
        // A cache that cannot be read is a miss. The fold reports real faults.
        let head = self
            .load_head(session, &registry.signature())
            .await
            .ok()??;
        self.head_stored(session, (head.last_seq, registry.id()));
        Some(Arc::new(head))
    }

    async fn load_head(
        &self,
        session: SessionId,
        signature: &str,
    ) -> Result<Option<Projection>, StoreError> {
        let payload: Option<Vec<u8>> = self
            .run_read_bounded("read_session_head", async |conn| {
                sqlx::query_scalar(
                    "SELECT payload FROM session_head \
                     WHERE session_id = ?1 AND reducer_version = ?2 AND last_seq = \
                         (SELECT seq FROM event_log WHERE session_id = ?1 \
                          ORDER BY seq DESC LIMIT 1)",
                )
                .bind(session.storage_key())
                .bind(i64::from(PROJECTION_REDUCER_VERSION))
                .fetch_optional(conn)
                .await
                .map_err(sqlite)
            })
            .await?;
        Ok(payload.and_then(|bytes| Projection::decode_snapshot_with(&bytes, signature).ok()))
    }

    fn head_stored(&self, session: SessionId, head: (u64, u64)) {
        self.stored_heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session, head);
    }

    /// Write the head in the background, unless the session is in a turn: its
    /// next event would make the row useless.
    fn store_head(
        &self,
        session: SessionId,
        projection: &Projection,
        registry: &Registry,
    ) -> Result<(), StoreError> {
        let Some(queue) = &self.write_queue else {
            return Ok(());
        };
        let last_seq = projection.last_seq;
        let head = (last_seq, registry.id());
        let in_turn = projection
            .session
            .messages
            .last()
            .is_some_and(|m| m.role == Role::Assistant && m.finish.is_none());
        let stored = self
            .stored_heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session)
            == Some(&head);
        if in_turn
            || stored
            || queue.is_degraded()
            || queue.wal_needs_truncate()
            || self.handoff.is_delegated()
        {
            return Ok(());
        }
        let payload = projection
            .head()
            .encode_snapshot_with(&registry.signature())?;
        let (store, limit) = (self.clone(), queue.write_timeout());
        tokio::spawn(async move {
            let write = persist(&store.writer_pool, session, last_seq, payload);
            match tokio::time::timeout(limit, write).await {
                Ok(Ok(true)) => store.head_stored(session, head),
                Ok(Err(error)) => tracing::debug!(%session, "session head not stored: {error}"),
                Ok(Ok(false)) | Err(_) => {}
            }
        });
        Ok(())
    }
}

async fn persist(
    writer: &SqlitePool,
    session: SessionId,
    last_seq: u64,
    payload: Vec<u8>,
) -> Result<bool, StoreError> {
    let result = sqlx::query(
        "INSERT INTO session_head (session_id, reducer_version, last_seq, payload) \
         SELECT ?1, ?2, ?3, ?4 \
         WHERE EXISTS (SELECT 1 FROM event_log WHERE seq = ?3 AND session_id = ?1) \
           AND EXISTS (SELECT 1 FROM session WHERE id = ?1) \
         ON CONFLICT(session_id) DO UPDATE SET \
             reducer_version = excluded.reducer_version, \
             last_seq = excluded.last_seq, \
             payload = excluded.payload \
         WHERE excluded.last_seq >= session_head.last_seq",
    )
    .bind(session.storage_key())
    .bind(i64::from(PROJECTION_REDUCER_VERSION))
    .bind(i64::try_from(last_seq).unwrap_or(i64::MAX))
    .bind(payload)
    .execute(writer)
    .await
    .map_err(sqlite)?;
    Ok(result.rows_affected() != 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::store::{
        ReducerBatch, ReducerRegistry, ReducerState, StateHandle, StatefulReducer,
        file_store_test_lock,
    };
    use hya_domain::domain::{Envelope, Event, FinishReason, MessageId};
    use serde_json::value::RawValue;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn stored(store: &SessionStore, session: SessionId) -> Option<i64> {
        sqlx::query_scalar("SELECT last_seq FROM session_head WHERE session_id = ?")
            .bind(session.storage_key())
            .fetch_optional(&store.read_pool)
            .await
            .unwrap()
    }

    /// Heads are written in the background.
    async fn wait_stored(store: &SessionStore, session: SessionId, seq: u64) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while stored(store, session).await != Some(seq as i64) {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_stored_head_is_the_fold_without_messages_until_the_next_event() {
        let _lock = file_store_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heads.db");
        let path = path.to_str().unwrap();
        let session = SessionId::new();
        let message = MessageId::new();
        let store = SessionStore::connect(path).await.unwrap();
        for event in [
            crate::events::project_session(session, None, "build", "fake", "/tmp"),
            crate::events::title(session, "kept".into()),
            crate::events::started(session, message, Role::Assistant),
        ] {
            store.append_event(session, &event).await.unwrap();
        }
        // A running turn writes no head.
        let running = store.read_session_head(session).await.unwrap();
        assert!(store.stored_heads.lock().unwrap().is_empty());
        assert_eq!(running.session.messages.len(), 1);
        let finished =
            crate::events::finished(session, message, Role::Assistant, FinishReason::Stop);
        let (seq, _) = store.append_event(session, &finished).await.unwrap();
        store.read_session_head(session).await.unwrap();
        wait_stored(&store, session, seq.0).await;
        let full = store.read_projection(session).await.unwrap();
        drop(store);

        let store = SessionStore::connect(path).await.unwrap();
        let head = store.read_session_head(session).await.unwrap();
        assert_eq!(*head, full.head());
        assert!(head.session.messages.is_empty() && full.session.messages.len() == 1);
        assert!(
            store.projections.get(session).is_none(),
            "no fold was needed"
        );

        // An older hya appends without knowing the table.
        sqlx::query("INSERT INTO event_log (session_id, ts, payload) VALUES (?, 9, ?)")
            .bind(session.storage_key())
            .bind(serde_json::to_string(&crate::events::title(session, "new".into())).unwrap())
            .execute(&store.writer_pool)
            .await
            .unwrap();
        let fresh = store.read_session_head(session).await.unwrap();
        assert_eq!(fresh.session.title.as_deref(), Some("new"));
        wait_stored(&store, session, fresh.last_seq).await;
        store.delete_session(session).await.unwrap();
        assert_eq!(stored(&store, session).await, None);
    }

    /// Counts events and shows them times `mul`.
    struct Counter {
        digest: &'static str,
        mul: u64,
        fail_apply: AtomicBool,
        fail_snapshot: AtomicBool,
        states: Mutex<Vec<u64>>,
    }

    impl Counter {
        fn new(digest: &'static str, mul: u64) -> Arc<Self> {
            Arc::new(Self {
                digest,
                mul,
                fail_apply: false.into(),
                fail_snapshot: false.into(),
                states: Mutex::default(),
            })
        }

        fn save(&self, count: u64) -> ReducerState {
            let mut states = self.states.lock().unwrap();
            states.push(count);
            ReducerState {
                handle: StateHandle(states.len() as u64 - 1),
                retained_bytes: 8,
            }
        }

        fn registry(self: &Arc<Self>) -> ReducerRegistry {
            ReducerRegistry::new(vec![Arc::clone(self) as _]).unwrap()
        }
    }

    impl StatefulReducer for Counter {
        fn bundle_id(&self) -> &str {
            "acme"
        }
        fn schema_version(&self) -> u32 {
            1
        }
        fn digest(&self) -> Option<&str> {
            Some(self.digest)
        }
        fn observed_bundles(&self) -> &[String] {
            &[]
        }
        fn create_initial(&self, _: SessionId) -> Result<ReducerState, StoreError> {
            Ok(self.save(0))
        }
        fn restore_snapshot(
            &self,
            _: SessionId,
            _: u64,
            raw: &[u8],
        ) -> Result<ReducerState, StoreError> {
            Ok(self.save(serde_json::from_slice::<u64>(raw)? / self.mul))
        }
        fn apply_batch(
            &self,
            base: StateHandle,
            events: &[&Envelope],
        ) -> Result<ReducerBatch, StoreError> {
            if self.fail_apply.load(Ordering::SeqCst) {
                return Err(StoreError::Reducer("apply failed".into()));
            }
            let count = self.states.lock().unwrap()[base.0 as usize] + events.len() as u64;
            Ok(ReducerBatch {
                state: self.save(count),
                dirty: true,
                tool_output_overrides: vec![],
            })
        }
        fn snapshot(&self, state: StateHandle) -> Result<Arc<RawValue>, StoreError> {
            if self.fail_snapshot.load(Ordering::SeqCst) {
                return Err(StoreError::Reducer("snapshot failed".into()));
            }
            let count = self.states.lock().unwrap()[state.0 as usize];
            Ok(serde_json::value::to_raw_value(&(count * self.mul))?.into())
        }
        fn release_states(&self, _: &[StateHandle]) {}
    }

    async fn tick(store: &SessionStore, session: SessionId) -> u64 {
        let event = Event::Extension {
            session,
            bundle: "acme".into(),
            kind: "tick".into(),
            payload: serde_json::Value::Null,
        };
        store.append_event(session, &event).await.unwrap().0.0
    }

    async fn open(path: &str, reducer: &Arc<Counter>) -> SessionStore {
        let store = SessionStore::connect(path).await.unwrap();
        store.set_reducer_registry(&reducer.registry());
        store
    }

    async fn counted(path: &str, reducer: &Arc<Counter>) -> (SessionStore, SessionId, u64) {
        let (store, session) = (open(path, reducer).await, SessionId::new());
        let created = crate::events::project_session(session, None, "build", "fake", "/tmp");
        store.append_event(session, &created).await.unwrap();
        let seq = tick(&store, session).await;
        (store, session, seq)
    }

    async fn assert_head_is_the_fold(store: &SessionStore, session: SessionId) {
        let head = store.read_session_head(session).await.unwrap();
        let full = store.read_projection_shared(session).await.unwrap();
        assert_eq!(head.extensions, full.extensions);
        assert!(!full.extensions.is_empty());
    }

    #[tokio::test]
    async fn a_head_belongs_to_the_reducers_that_folded_it() {
        let _lock = file_store_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heads.db");
        let path = path.to_str().unwrap();
        let (v1, v2) = (Counter::new("v1", 1), Counter::new("v2", 10));
        let (store, session, _) = counted(path, &v1).await;
        // A turn keeps its generation while a bundle update is published.
        store.pin_session_reducers(session, &v1.registry());
        store.set_reducer_registry(&v2.registry());
        let seq = tick(&store, session).await;
        store.read_session_head(session).await.unwrap();
        wait_stored(&store, session, seq).await;
        store.unpin_session_reducers(&[session]);
        assert_head_is_the_fold(&store, session).await;
        drop(store);
        let store = open(path, &v2).await;
        assert_head_is_the_fold(&store, session).await;

        // The head of the old reducers is replaced within the same process.
        store.set_reducer_registry(&v1.registry());
        store.read_session_head(session).await.unwrap();
        let signature = store.projections.signature();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store
                .load_head(session, &signature)
                .await
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_failing_bundle_leaves_no_head_and_fails_no_core_read() {
        let _lock = file_store_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heads.db");
        let path = path.to_str().unwrap();
        let counter = Counter::new("v1", 1);
        let (store, session, _) = counted(path, &counter).await;
        counter.fail_snapshot.store(true, Ordering::SeqCst);
        store.read_session_head_core(session).await.unwrap();
        counter.fail_snapshot.store(false, Ordering::SeqCst);
        drop(store);

        let store = open(path, &counter).await;
        counter.fail_apply.store(true, Ordering::SeqCst);
        store.read_session_head(session).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(stored(&store, session).await, None);
        counter.fail_apply.store(false, Ordering::SeqCst);
        assert_head_is_the_fold(&store, session).await;
    }
}
