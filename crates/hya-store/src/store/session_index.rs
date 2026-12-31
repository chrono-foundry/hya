//! In-memory index of the `session` rows, for lists and lookups.
//!
//! The first list seeds it from the `session` table, and the writer updates it
//! at its publication boundary. No query here reads the whole event log, so a
//! list costs the number of sessions, not the size of their history.

use crate::store::error::sqlite;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock};

use hya_domain::domain::{Envelope, Event, ProjectId, SessionId};
use sqlx::{Row as _, SqliteConnection};

use crate::store::{SessionInfo, StoreError, decode_session_key};

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    started_millis: i64,
    updated_millis: i64,
    has_session_created: bool,
    parent: Option<SessionId>,
    project: Option<ProjectId>,
}

impl Entry {
    pub(crate) fn info(&self, session: SessionId) -> SessionInfo {
        SessionInfo {
            session,
            started_millis: self.started_millis,
            updated_millis: self.updated_millis,
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionSummaryIndex {
    enabled: AtomicBool,
    permanently_disabled: AtomicBool,
    entries: RwLock<HashMap<SessionId, Entry>>,
    /// One seed read at a time: later callers wait and reuse its result.
    pub(crate) seeding: tokio::sync::Mutex<()>,
}

impl SessionSummaryIndex {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn is_permanently_disabled(&self) -> bool {
        self.permanently_disabled.load(Ordering::Acquire)
    }

    /// Fast path for a freshly created/empty database: enable immediately with
    /// no full-table `GROUP BY` scan.
    pub(crate) fn enable_empty(&self) {
        if self.is_permanently_disabled() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        guard.clear();
        drop(guard);
        self.enabled.store(true, Ordering::Release);
    }

    /// Permanently disable the in-memory index after an ambiguous commit/delete
    /// failure so reads fall back to SQLite instead of serving stale state.
    pub(crate) fn disable(&self) {
        self.permanently_disabled.store(true, Ordering::Release);
        self.invalidate();
    }

    /// A later list seeds a fresh index.
    pub(super) fn invalidate(&self) {
        self.enabled.store(false, Ordering::Release);
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        guard.clear();
    }

    pub(crate) fn contains_any(&self, sessions: &[SessionId]) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        sessions.iter().any(|session| guard.contains_key(session))
    }

    /// Enable the index with the rows that the caller read under the writer barrier.
    pub(crate) fn seed(&self, entries: HashMap<SessionId, Entry>) {
        *self.entries.write().unwrap_or_else(PoisonError::into_inner) = entries;
        self.enabled.store(true, Ordering::Release);
    }

    /// Record a batch of newly visible envelopes at the publication boundary.
    pub(crate) fn record_events<'a>(
        &self,
        events: impl IntoIterator<Item = (SessionId, &'a Envelope)>,
    ) {
        if !self.is_enabled() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        for (session, env) in events {
            let entry = guard.entry(session).or_insert_with(|| Entry {
                started_millis: env.ts_millis,
                updated_millis: env.ts_millis,
                has_session_created: false,
                parent: None,
                project: None,
            });
            entry.updated_millis = entry.updated_millis.max(env.ts_millis);
            if let Event::SessionCreated {
                parent, project, ..
            } = &env.event
                && !entry.has_session_created
            {
                entry.has_session_created = true;
                entry.started_millis = env.ts_millis;
                entry.parent = *parent;
                entry.project = *project;
            }
        }
    }

    pub(crate) fn remove_all(&self, sessions: impl IntoIterator<Item = SessionId>) {
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        if !self.is_enabled() {
            return;
        }
        for session in sessions {
            guard.remove(&session);
        }
    }

    /// Whether the index holds `session`. It does not know a log without
    /// `session_created`, so ask SQLite when this is false.
    pub(crate) fn contains(&self, session: SessionId) -> bool {
        self.contains_any(&[session])
    }

    /// Returns `true` if `session` belongs to a project (or if index is disabled,
    /// conservatively returns `true` so `session.last_event_ts` is still updated).
    pub(crate) fn has_project(&self, session: SessionId) -> bool {
        if !self.is_enabled() {
            return true;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(&session)
            .is_some_and(|entry| entry.project.is_some())
    }

    pub(crate) fn cached_parent(&self, session: SessionId) -> Option<Option<SessionId>> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(&session)
            .filter(|entry| entry.has_session_created)
            .map(|entry| entry.parent)
    }

    pub(crate) fn session_info(&self, session: SessionId) -> Option<SessionInfo> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(&session)
            .filter(|entry| entry.has_session_created)
            .map(|entry| entry.info(session))
    }

    /// The sessions that `filter` selects, or `None` while the index is not seeded.
    pub(crate) fn list(&self, filter: &ListFilter) -> Option<Vec<SessionInfo>> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        Some(filter.select(&guard))
    }
}

/// Which sessions a list returns, newest-updated first.
pub(crate) struct ListFilter {
    pub(crate) project: Option<ProjectId>,
    pub(crate) since_millis: i64,
    pub(crate) limit: usize,
    pub(crate) exclude: Option<SessionId>,
}

impl ListFilter {
    pub(crate) fn select(&self, entries: &HashMap<SessionId, Entry>) -> Vec<SessionInfo> {
        let mut out: Vec<_> = entries
            .iter()
            .filter(|(session, entry)| {
                entry.has_session_created
                    && (self.project.is_none() || entry.project == self.project)
                    && entry.updated_millis >= self.since_millis
                    && self.exclude.as_ref() != Some(session)
            })
            .map(|(session, entry)| entry.info(*session))
            .collect();
        // Sort by the integer key first. Storage keys share a fixed prefix, so
        // SessionId order matches SQLite BLOB order within each timestamp.
        out.sort_unstable_by_key(|row| Reverse(row.updated_millis));
        for tied in out.chunk_by_mut(|a, b| a.updated_millis == b.updated_millis) {
            if tied.len() > 1 {
                tied.sort_unstable_by_key(|a| Reverse(a.session));
            }
        }
        out.truncate(self.limit);
        out
    }
}

pub(super) fn rows_sql(activity: bool, one: bool) -> String {
    let updated = if activity {
        "COALESCE(CASE WHEN s.project_id IS NOT NULL THEN s.last_event_ts END, \
                  (SELECT e.ts FROM event_log e WHERE e.session_id = s.id \
                   ORDER BY e.seq DESC LIMIT 1), \
                  s.created_at)"
    } else {
        "COALESCE((SELECT MAX(e.ts) FROM event_log e WHERE e.session_id = s.id), s.created_at)"
    };
    let one = if one { "WHERE s.id = ?" } else { "" };
    format!(
        "SELECT s.id, s.created_at, s.parent_id, s.project_id, {updated} AS updated \
         FROM session s {one}"
    )
}

/// The `session` rows, of all sessions or of `only`.
///
/// Every writer keeps `last_event_ts` current for project sessions, in the
/// transaction of the event. The other sessions take the time of the last event
/// from its index. A read-only database from before that column (`activity`
/// false) has only the events to ask.
pub(crate) async fn read_rows(
    conn: &mut SqliteConnection,
    activity: bool,
    only: Option<SessionId>,
) -> Result<HashMap<SessionId, Entry>, StoreError> {
    let sql = rows_sql(activity, only.is_some());
    let mut query = sqlx::query(&sql);
    if let Some(session) = only {
        query = query.bind(session.storage_key());
    }
    let rows = query.fetch_all(conn).await.map_err(sqlite)?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let key: Vec<u8> = row.try_get("id").map_err(sqlite)?;
        let session = decode_session_key(&key)?;
        let parent = row
            .try_get::<Option<Vec<u8>>, _>("parent_id")
            .map_err(sqlite)?
            .map(|raw| decode_session_key(&raw))
            .transpose()?;
        let project = row
            .try_get::<Option<String>, _>("project_id")
            .map_err(sqlite)?
            .map(|raw| {
                raw.parse().map_err(|error| {
                    StoreError::SessionKeyData(format!("invalid project for {session}: {error}"))
                })
            })
            .transpose()?;
        map.insert(
            session,
            Entry {
                started_millis: row.try_get("created_at").map_err(sqlite)?,
                updated_millis: row.try_get("updated").map_err(sqlite)?,
                has_session_created: true,
                parent,
                project,
            },
        );
    }
    Ok(map)
}
