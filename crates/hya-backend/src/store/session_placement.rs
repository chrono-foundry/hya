use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, ProjectId, SessionId};
use sqlx::Row;

use crate::store::{SessionStore, StoreError, decode_session_key};

/// Session placement and latest archive state for initializing live indexes.
pub struct SessionPlacement {
    /// Whether the session has no parent.
    pub is_root: bool,
    /// The session's recorded Project, if any.
    pub project: Option<ProjectId>,
    /// Whether the session is archived.
    pub archived: bool,
    /// Sequence of the latest archive/unarchive event, or zero if none.
    pub archive_seq: EventSeq,
}

/// A change to the session placement index at the store visibility boundary.
#[derive(Clone, Copy, Debug)]
pub enum SessionPlacementChange {
    /// A session became visible with its immutable parent and Project.
    Created(SessionId, Option<SessionId>, Option<ProjectId>),
    /// A session changed archive state at the given event sequence.
    Archived(SessionId, EventSeq, bool),
    /// A session's log was removed.
    Deleted(SessionId),
}

/// Inline callback for enqueueing a visible placement change.
pub type SessionPlacementObserver = dyn Fn(SessionPlacementChange) + Send + Sync;

#[derive(Default)]
pub(crate) struct PlacementFeed {
    observers: OnceLock<Mutex<Vec<Weak<SessionPlacementObserver>>>>,
    // Memory stores have no write queue to order publication after COMMIT.
    pub(crate) memory_writer: Arc<tokio::sync::Mutex<()>>,
}

impl PlacementFeed {
    pub(crate) fn observed(&self) -> bool {
        self.observers.get().is_some()
    }

    pub(crate) fn event(&self, envelope: &Envelope) {
        let change = match envelope.event {
            Event::SessionCreated {
                session,
                parent,
                project,
                ..
            } => SessionPlacementChange::Created(session, parent, project),
            Event::SessionArchived { session, .. } => {
                SessionPlacementChange::Archived(session, envelope.seq, true)
            }
            Event::SessionUnarchived { session } => {
                SessionPlacementChange::Archived(session, envelope.seq, false)
            }
            _ => return,
        };
        self.publish(change);
    }

    pub(crate) fn deleted(&self, ids: &[SessionId]) {
        for &id in ids {
            self.publish(SessionPlacementChange::Deleted(id));
        }
    }

    fn publish(&self, change: SessionPlacementChange) {
        if let Some(observers) = self.observers.get() {
            observers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|observer| {
                    let Some(observer) = observer.upgrade() else {
                        return false;
                    };
                    observer(change);
                    true
                });
        }
    }
}

impl SessionStore {
    /// Enqueue placement changes from the writer before reading a startup snapshot.
    /// Retain the observer while subscribed. It runs under the writer's
    /// publication barrier and must only enqueue the supplied change.
    pub fn observe_session_placements(&self, observer: &Arc<SessionPlacementObserver>) {
        self.placements
            .observers
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(observer));
    }

    /// Read placement rows and indexed archive state without folding transcripts.
    /// Include RAM-acknowledged writes that have yet to reach SQLite.
    pub async fn session_placements(
        &self,
    ) -> Result<HashMap<SessionId, SessionPlacement>, StoreError> {
        // Capture RAM first so a flush can't move a change past both snapshots.
        let queued = self
            .write_queue
            .as_ref()
            .map(|queue| queue.acknowledged_batches())
            .unwrap_or_default();
        let rows = self
            .run_read_bounded("session_placements", async |conn| {
                Ok(sqlx::query(
                    "SELECT s.id, s.parent_id IS NULL AS is_root, s.project_id,
                            a.seq AS archive_seq, json_extract(a.payload, '$.type') AS archive_kind
                     FROM session s LEFT JOIN event_log a ON a.seq = (
                        SELECT seq FROM event_log WHERE session_id = s.id
                          AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END
                              IN ('session_archived', 'session_unarchived')
                        ORDER BY seq DESC LIMIT 1
                     )",
                )
                .fetch_all(conn)
                .await?)
            })
            .await?;
        let mut placements = HashMap::with_capacity(rows.len());
        for row in rows {
            let id = decode_session_key(row.try_get::<&[u8], _>("id")?)?;
            let project = row
                .try_get::<Option<&str>, _>("project_id")?
                .map(str::parse)
                .transpose()
                .map_err(|error| {
                    StoreError::SessionKeyData(format!("invalid project for {id}: {error}"))
                })?;
            placements.insert(
                id,
                SessionPlacement {
                    is_root: row.try_get("is_root")?,
                    project,
                    archived: row.try_get::<Option<&str>, _>("archive_kind")?
                        == Some("session_archived"),
                    archive_seq: EventSeq(
                        row.try_get::<Option<i64>, _>("archive_seq")?.unwrap_or(0) as u64,
                    ),
                },
            );
        }
        for batch in queued {
            for (_, envelope, _) in &batch.events {
                let archived = match envelope.event {
                    Event::SessionCreated {
                        session,
                        parent,
                        project,
                        ..
                    } => {
                        placements.entry(session).or_insert(SessionPlacement {
                            is_root: parent.is_none(),
                            project,
                            archived: false,
                            archive_seq: EventSeq(0),
                        });
                        continue;
                    }
                    Event::SessionArchived { .. } => true,
                    Event::SessionUnarchived { .. } => false,
                    _ => continue,
                };
                if let Some(session) = envelope.event.session()
                    && let Some(row) = placements.get_mut(&session)
                    && envelope.seq > row.archive_seq
                {
                    row.archived = archived;
                    row.archive_seq = envelope.seq;
                }
            }
        }
        Ok(placements)
    }
}
