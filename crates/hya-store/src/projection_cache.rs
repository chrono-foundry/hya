//! Replay-consistent projection cache.
//!
//! `read_projection` used to decode and fold a session's whole event log on
//! every call. This module keeps the shared reducer's output cached at two
//! levels, both pure caches of the event log (never a source of truth):
//!
//! - an in-process map `session -> Arc<Projection>` shared by every clone of a
//!   [`crate::SessionStore`], advanced by writer publication and SQLite
//!   folds of events after the cached projection's `last_seq`;
//! - durable rows in `projection_snapshot`, written every
//!   [`DEFAULT_SNAPSHOT_INTERVAL`] newly folded events, so a restarted process
//!   folds only the tail instead of the whole log.
//!
//! Invariants that make "cached base + tail" equal a full replay:
//!
//! - `event_log` is append-only per session (the only removal is
//!   `delete_session`, which drops every row of the session and its
//!   descendants) and `seq` is a
//!   global AUTOINCREMENT assigned under SQLite's single writer, so commit
//!   order equals `seq` order and every event with `seq <= last_seq` of a
//!   session is visible once the event at `last_seq` is.
//! - Every SQLite fold re-reads the base's anchor event (`seq = last_seq` of the same
//!   session). A missing anchor — deleted session, restored older database —
//!   discards the base and folds the full log.
//! - A durable snapshot is trusted only under the running
//!   [`PROJECTION_REDUCER_VERSION`] and only if it decodes; otherwise it is
//!   ignored and later overwritten.
//! - Folds inside a writer transaction may see the transaction's own
//!   uncommitted events, so they read the cache but never write it back.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use futures::TryStreamExt as _;
use hashlink::LinkedHashMap;
use hya_proto::{
    Envelope, EventSeq, PROJECTION_REDUCER_VERSION, Projection, ProjectionReducer,
    ProjectionReducerRegistry, SessionId,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row as _, SqliteConnection};

use crate::{StoreError, projection_size};

/// Newly folded events after which a read persists a durable snapshot.
pub(crate) const DEFAULT_SNAPSHOT_INTERVAL: u64 = 1_024;

/// Default estimated projection heap budget (1.5 GiB per store).
pub const DEFAULT_PROJECTION_CACHE_BYTES: usize = 1_610_612_736;

/// Shared in-process projection cache (one per opened database).
pub(crate) struct ProjectionCache {
    entries: Mutex<Entries>,
    reducers: RwLock<Arc<ProjectionReducerRegistry>>,
    reducers_epoch: AtomicU64,
    snapshot_interval: AtomicU64,
    spill: Arc<tokio::sync::Mutex<()>>,
    spill_requests: AtomicU64,
}

struct Entry {
    projection: Arc<Projection>,
    persisted_seq: u64,
    unpersisted: u64,
    // None means no exact disk watermark. It is evicted with the projection.
    committed_seq: Option<u64>,
    bytes: usize,
}

#[derive(Default)]
struct Pin {
    count: usize,
    /// Last estimate, including sessions too large to retain in the cache.
    bytes: usize,
}

struct Entries {
    idle: LinkedHashMap<SessionId, Entry>,
    pinned: LinkedHashMap<SessionId, Entry>,
    pins: HashMap<SessionId, Pin>,
    bytes: usize,
    pinned_bytes: usize,
    budget: usize,
    spill_target: Option<(SessionId, usize)>,
    oversized: LinkedHashMap<SessionId, Entry>,
    retained: LinkedHashMap<usize, (Weak<Projection>, usize)>,
    retained_bytes: usize,
}

impl Entries {
    fn get(&mut self, session: SessionId) -> Option<&mut Entry> {
        self.idle
            .to_back(&session)
            .or_else(|| self.pinned.to_back(&session))
    }

    fn remove(&mut self, session: SessionId, owned_refs: usize) -> Option<Entry> {
        let entry = self
            .idle
            .remove(&session)
            .or_else(|| self.pinned.remove(&session))?;
        self.retire(&entry, owned_refs);
        Some(entry)
    }

    fn retire(&mut self, entry: &Entry, owned_refs: usize) {
        self.bytes -= entry.bytes;
        if Arc::strong_count(&entry.projection) > owned_refs {
            let key = Arc::as_ptr(&entry.projection) as usize;
            if self
                .retained
                .insert(key, (Arc::downgrade(&entry.projection), entry.bytes))
                .is_none()
            {
                self.retained_bytes += entry.bytes;
            }
        }
    }

    fn reap_retained(&mut self, limit: usize) {
        for _ in 0..self.retained.len().min(limit) {
            let Some((key, (projection, bytes))) = self.retained.pop_front() else {
                break;
            };
            if projection.strong_count() == 0 {
                self.retained_bytes -= bytes;
            } else {
                self.retained.insert(key, (projection, bytes));
            }
        }
    }

    fn total_bytes(&self) -> usize {
        self.bytes + self.retained_bytes
    }

    fn spill_target(&mut self) -> Option<usize> {
        let (requester, target) = self.spill_target?;
        if !self.pins.contains_key(&requester)
            || self.pinned.contains_key(&requester)
            || self.pinned_bytes + self.retained_bytes <= self.budget
        {
            self.spill_target = None;
            return None;
        }
        Some(target)
    }

    fn set_pinned_bytes(&mut self, session: SessionId, bytes: usize) {
        if let Some(pin) = self.pins.get_mut(&session) {
            self.pinned_bytes = self.pinned_bytes - pin.bytes + bytes;
            pin.bytes = bytes;
        }
    }

    fn clear(&mut self) {
        while let Some((_, entry)) = self
            .idle
            .pop_front()
            .or_else(|| self.pinned.pop_front())
            .or_else(|| self.oversized.pop_front())
        {
            self.retire(&entry, 1);
        }
        self.pinned_bytes = 0;
        self.spill_target = None;
        for pin in self.pins.values_mut() {
            pin.bytes = 0;
        }
    }

    fn trim_idle(&mut self, target: usize) {
        while self.total_bytes() > target {
            let Some((_, entry)) = self.idle.pop_front() else {
                break;
            };
            self.retire(&entry, 1);
        }
    }

    fn request_spill(&mut self, session: SessionId, target: usize) {
        if self.spill_target().is_none_or(|old| target <= old) {
            self.spill_target = Some((session, target));
        }
    }

    fn insert(&mut self, session: SessionId, entry: Entry) {
        self.remove(session, 1);
        self.set_pinned_bytes(session, entry.bytes);
        if entry.bytes > self.budget {
            return;
        }
        let key = Arc::as_ptr(&entry.projection) as usize;
        let already_charged = self.retained.get(&key).map_or(0, |(_, bytes)| *bytes);
        let target = self.budget - entry.bytes + already_charged;
        self.reap_retained(if self.total_bytes() > target {
            usize::MAX
        } else {
            1
        });
        self.trim_idle(target);
        let pinned = self.pins.contains_key(&session);
        if self.total_bytes() > target {
            if pinned {
                self.request_spill(session, target);
            }
            return;
        }
        if self.retained.remove(&key).is_some() {
            self.retained_bytes -= already_charged;
        }
        self.bytes += entry.bytes;
        if pinned {
            self.pinned.insert(session, entry);
        } else {
            self.idle.insert(session, entry);
        }
    }
}

/// Keeps a session in the active tier until every owner drops its guard.
#[must_use = "the projection is pinned only while the guard is held"]
pub struct ProjectionPinGuard {
    cache: Arc<ProjectionCache>,
    session: SessionId,
}

impl Drop for ProjectionPinGuard {
    fn drop(&mut self) {
        let mut entries = self.cache.entries();
        let Some(pin) = entries.pins.get_mut(&self.session) else {
            return;
        };
        pin.count -= 1;
        if pin.count == 0 {
            entries.set_pinned_bytes(self.session, 0);
            entries.pins.remove(&self.session);
            if let Some(entry) = entries.pinned.remove(&self.session) {
                entries.idle.insert(self.session, entry);
            }
            entries.reap_retained(usize::MAX);
            entries.spill_target();
        }
    }
}

/// Starting point for one fold.
pub(crate) struct Base {
    pub(crate) projection: Arc<Projection>,
    pub(crate) persisted_seq: u64,
    pub(crate) unpersisted: u64,
    pub(crate) bytes: Option<usize>,
}

/// Database read completed; applying the decoded tail requires no await.
pub(crate) struct PreparedFold {
    projection: Arc<Projection>,
    tail: Vec<Envelope>,
    reducers: Arc<ProjectionReducerRegistry>,
    applied: u64,
    rebuilt: bool,
    bytes: Option<usize>,
    missing_anchor: Option<Arc<Projection>>,
}

impl PreparedFold {
    pub(crate) fn with_base_bytes(mut self, bytes: Option<usize>) -> Self {
        if !self.rebuilt {
            self.bytes = bytes;
        }
        self
    }

    pub(crate) fn final_seq(&self) -> u64 {
        self.tail
            .last()
            .map_or(self.projection.last_seq, |env| env.seq.0)
    }

    pub(crate) fn finish(mut self) -> Folded {
        if !self.tail.is_empty() {
            let projection = Arc::make_mut(&mut self.projection);
            for envelope in self.tail {
                projection.apply_with(&envelope, &self.reducers);
            }
        }
        Folded {
            projection: self.projection,
            applied: self.applied,
            rebuilt: self.rebuilt,
        }
    }
}

/// Result of folding a session log onto a base.
pub(crate) struct Folded {
    pub(crate) projection: Arc<Projection>,
    /// Events applied on top of the base (the whole log when `rebuilt`).
    pub(crate) applied: u64,
    /// The base was absent or its anchor was gone: the whole log was folded.
    pub(crate) rebuilt: bool,
}

impl ProjectionCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(Entries {
                idle: LinkedHashMap::new(),
                pinned: LinkedHashMap::new(),
                pins: HashMap::new(),
                bytes: 0,
                pinned_bytes: 0,
                budget: DEFAULT_PROJECTION_CACHE_BYTES,
                spill_target: None,
                oversized: LinkedHashMap::new(),
                retained: LinkedHashMap::new(),
                retained_bytes: 0,
            }),
            reducers: RwLock::new(Arc::new(ProjectionReducerRegistry::new())),
            reducers_epoch: AtomicU64::new(0),
            snapshot_interval: AtomicU64::new(DEFAULT_SNAPSHOT_INTERVAL),
            spill: Arc::new(tokio::sync::Mutex::new(())),
            spill_requests: AtomicU64::new(0),
        }
    }

    pub(crate) fn pin(self: &Arc<Self>, session: SessionId) -> ProjectionPinGuard {
        let mut entries = self.entries();
        entries.pins.entry(session).or_default().count += 1;
        if let Some(entry) = entries.idle.remove(&session) {
            entries.set_pinned_bytes(session, entry.bytes);
            entries.pinned.insert(session, entry);
        }
        ProjectionPinGuard {
            cache: Arc::clone(self),
            session,
        }
    }

    pub(crate) fn under_pressure(&self) -> bool {
        let mut entries = self.entries();
        let high_water = entries.budget - entries.budget / 10;
        if entries.pinned_bytes + entries.retained_bytes < high_water {
            return false;
        }
        entries.reap_retained(usize::MAX);
        entries.pinned_bytes + entries.retained_bytes >= high_water
    }

    pub(crate) fn set_budget(&self, bytes: usize) {
        let mut entries = self.entries();
        // Runtime composition sets this before the first turn or service.
        entries.trim_idle(bytes);
        while entries.bytes > bytes {
            let Some((_, entry)) = entries.pinned.pop_front() else {
                break;
            };
            entries.retire(&entry, 1);
        }
        entries.budget = bytes;
        entries.spill_target = None;
    }

    pub(crate) fn bytes(&self) -> usize {
        let mut entries = self.entries();
        entries.reap_retained(usize::MAX);
        entries.total_bytes()
    }

    pub(crate) fn is_pinned_uncached(&self, session: SessionId) -> bool {
        let entries = self.entries();
        entries.pins.contains_key(&session) && !entries.pinned.contains_key(&session)
    }

    pub(crate) fn kick_spill(
        self: &Arc<Self>,
        writer: &sqlx::SqlitePool,
        timeout: std::time::Duration,
    ) {
        if !self.needs_spill() {
            return;
        }
        self.spill_requests.fetch_add(1, Ordering::AcqRel);
        let Ok(guard) = Arc::clone(&self.spill).try_lock_owned() else {
            return;
        };
        let cache = Arc::clone(self);
        let writer = writer.clone();
        tokio::spawn(async move {
            loop {
                let observed = cache.spill_requests.load(Ordering::Acquire);
                if !cache.spill_one(&writer, timeout).await {
                    drop(guard);
                    if observed != cache.spill_requests.load(Ordering::Acquire) {
                        cache.kick_spill(&writer, timeout);
                    }
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
    }

    fn needs_spill(&self) -> bool {
        let entries = self.entries();
        entries.spill_target.is_some() || !entries.oversized.is_empty()
    }

    pub(crate) async fn spill_pinned(
        self: &Arc<Self>,
        writer: &sqlx::SqlitePool,
        timeout: std::time::Duration,
    ) {
        if !self.needs_spill() {
            return;
        }
        let observed = self.spill_requests.load(Ordering::Acquire);
        let Ok(guard) = self.spill.try_lock() else {
            return;
        };
        self.spill_one(writer, timeout).await;
        drop(guard);
        if observed != self.spill_requests.load(Ordering::Acquire) {
            self.kick_spill(writer, timeout);
        }
    }

    async fn spill_one(&self, writer: &sqlx::SqlitePool, timeout: std::time::Duration) -> bool {
        let (session, projection, epoch, reducers, oversized) = {
            let mut entries = self.entries();
            if let Some((&session, entry)) = entries.oversized.front() {
                (
                    session,
                    Arc::clone(&entry.projection),
                    self.reducers_epoch(),
                    self.reducers(),
                    true,
                )
            } else {
                entries.reap_retained(8);
                let Some(target) = entries.spill_target() else {
                    return false;
                };
                entries.trim_idle(target);
                if entries.total_bytes() <= target {
                    entries.spill_target = None;
                    return false;
                }
                // Rotate held entries with a fixed probe budget. A held
                // projection can become eligible on a subsequent notification.
                let mut victim = None;
                for _ in 0..entries.pinned.len().min(8) {
                    let Some((&session, entry)) = entries.pinned.front() else {
                        break;
                    };
                    if Arc::strong_count(&entry.projection) == 1 {
                        victim = Some(session);
                        break;
                    }
                    entries.pinned.to_back(&session);
                }
                let Some(session) = victim else { return false };
                let Some(entry) = entries.pinned.get(&session) else {
                    return false;
                };
                if entry.persisted_seq == entry.projection.last_seq {
                    entries.remove(session, 1);
                    return true;
                }
                (
                    session,
                    Arc::clone(&entry.projection),
                    self.reducers_epoch(),
                    self.reducers(),
                    false,
                )
            }
        };
        let last_seq = projection.last_seq;
        let payload = match projection.encode_snapshot_with(&reducers.signature()) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::debug!(%session, %error, "projection spill snapshot not encoded");
                return false;
            }
        };
        let result = crate::write_queue::run_with_timeout("spill_projection", timeout, async {
            let mut conn = writer.acquire().await?;
            persist_snapshot(&mut conn, session, last_seq, &payload).await
        })
        .await;
        match result {
            Ok(true) => {}
            Ok(false) if oversized => {}
            Ok(false) => return false,
            Err(error) => {
                tracing::debug!(%session, %error, "projection spill snapshot not persisted");
                return false;
            }
        }
        let mut entries = self.entries();
        if self.reducers_epoch() != epoch {
            return false;
        }
        if oversized {
            if entries
                .oversized
                .get(&session)
                .is_some_and(|entry| Arc::ptr_eq(&entry.projection, &projection))
            {
                drop(projection);
                if let Some(entry) = entries.oversized.remove(&session) {
                    entries.retire(&entry, 1);
                }
            }
        } else if let Some(entry) = entries.pinned.get_mut(&session)
            && Arc::ptr_eq(&entry.projection, &projection)
        {
            entry.persisted_seq = last_seq;
            entry.unpersisted = 0;
            drop(projection);
            if let Some(target) = entries.spill_target() {
                entries.trim_idle(target);
                if entries.total_bytes() > target
                    && entries
                        .pinned
                        .get(&session)
                        .is_some_and(|entry| Arc::strong_count(&entry.projection) == 1)
                {
                    entries.remove(session, 1);
                }
            }
        }
        true
    }

    pub(crate) fn reducers(&self) -> Arc<ProjectionReducerRegistry> {
        Arc::clone(
            &self
                .reducers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn set_reducers(&self, next: ProjectionReducerRegistry) {
        let mut entries = self.entries();
        let mut guard = self
            .reducers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.signature() != next.signature() {
            entries.clear();
            self.reducers_epoch.fetch_add(1, Ordering::Release);
        }
        *guard = Arc::new(next);
    }

    pub(crate) fn register_reducer(&self, reducer: Arc<dyn ProjectionReducer>) {
        let mut entries = self.entries();
        let mut guard = self
            .reducers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = (**guard).clone();
        next.register(reducer);
        entries.clear();
        self.reducers_epoch.fetch_add(1, Ordering::Release);
        *guard = Arc::new(next);
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn reducers_epoch(&self) -> u64 {
        self.reducers_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn snapshot_interval(&self) -> u64 {
        self.snapshot_interval.load(Ordering::Relaxed)
    }

    pub(crate) fn set_snapshot_interval(&self, events: u64) {
        self.snapshot_interval
            .store(events.max(1), Ordering::Relaxed);
    }

    pub(crate) fn known_sessions(&self) -> Vec<SessionId> {
        let entries = self.entries();
        entries
            .idle
            .iter()
            .chain(entries.pinned.iter())
            .filter_map(|(&id, entry)| entry.projection.session.id.map(|_| id))
            .collect()
    }

    /// The cached base for `session`, if any.
    pub(crate) fn get(&self, session: SessionId) -> Option<Base> {
        let mut entries = self.entries();
        let entry = entries.get(session)?;
        Some(Base {
            projection: Arc::clone(&entry.projection),
            persisted_seq: entry.persisted_seq,
            unpersisted: entry.unpersisted,
            bytes: Some(entry.bytes),
        })
    }

    pub(crate) fn verified_projection(
        &self,
        session: SessionId,
        queued_seq: u64,
    ) -> Option<Arc<Projection>> {
        let mut entries = self.entries();
        let entry = entries.get(session)?;
        let visible_seq = entry.committed_seq?.max(queued_seq);
        (entry.projection.last_seq == visible_seq).then(|| Arc::clone(&entry.projection))
    }

    // A periodic snapshot must describe committed rows only.
    pub(crate) fn periodic_snapshot(&self, session: SessionId) -> Option<(Arc<Projection>, u64)> {
        let entries = self.entries();
        let entry = entries
            .idle
            .get(&session)
            .or_else(|| entries.pinned.get(&session))?;
        let seq = entry.projection.last_seq;
        (entry.committed_seq == Some(seq)
            && seq > entry.persisted_seq
            && entry.unpersisted >= self.snapshot_interval())
        .then(|| (Arc::clone(&entry.projection), self.reducers_epoch()))
    }

    pub(crate) fn invalidate_watermarks(&self, sessions: impl IntoIterator<Item = SessionId>) {
        let mut entries = self.entries();
        let Entries { idle, pinned, .. } = &mut *entries;
        for session in sessions {
            if let Some(entry) = idle.get_mut(&session).or_else(|| pinned.get_mut(&session)) {
                entry.committed_seq = None;
            }
        }
    }

    /// Update snapshot durability counters only if `session` is still cached at `last_seq`.
    /// Never re-inserts a fold that was evicted or invalidated during snapshot encoding.
    pub(crate) fn mark_persisted(&self, session: SessionId, last_seq: u64, epoch: u64) {
        let mut entries = self.entries();
        if self.reducers_epoch() != epoch {
            return;
        }
        let Entries { idle, pinned, .. } = &mut *entries;
        let entry = idle.get_mut(&session).or_else(|| pinned.get_mut(&session));
        if let Some(entry) = entry
            && entry.projection.last_seq == last_seq
        {
            entry.persisted_seq = last_seq;
            entry.unpersisted = 0;
        }
    }

    /// Advance an active cached fold without holding the cache mutex while running reducers.
    /// RAM acknowledgements may also initialize a provisional fold from `SessionCreated`.
    pub(crate) fn apply_envelope(
        &self,
        session: SessionId,
        env: &Envelope,
        committed: bool,
    ) -> bool {
        let reducers = self.reducers();
        let base = {
            let mut entries = self.entries();
            if let Some(entry) = entries.get(session) {
                if committed && let Some(seq) = &mut entry.committed_seq {
                    *seq = (*seq).max(env.seq.0);
                }
                if env.seq.0 <= entry.projection.last_seq {
                    return committed
                        && entry.committed_seq == Some(entry.projection.last_seq)
                        && entry.unpersisted >= self.snapshot_interval();
                }
                // Temporarily take ownership so `Arc::make_mut` avoids cloning when
                // no external reader holds an `Arc<Projection>`.
                entries.remove(session, 1)
            } else if !committed && matches!(env.event, hya_proto::Event::SessionCreated { .. }) {
                None
            } else {
                return false;
            }
        };
        let (mut entry, base_seq) = match base {
            Some(entry) => {
                let base_seq = entry.projection.last_seq;
                (entry, base_seq)
            }
            None => {
                let projection = Arc::new(Projection::default());
                let bytes = projection_size::projection_bytes(&projection);
                (
                    Entry {
                        projection,
                        bytes,
                        persisted_seq: 0,
                        unpersisted: 0,
                        committed_seq: None,
                    },
                    0,
                )
            }
        };
        apply_sized_tail(
            &mut entry.projection,
            &mut entry.bytes,
            std::slice::from_ref(env),
            &reducers,
        );
        entry.unpersisted += 1;
        let mut entries = self.entries();
        if !Arc::ptr_eq(&reducers, &self.reducers()) {
            return false;
        }
        if let Some(existing) = entries.get(session) {
            if existing.projection.last_seq >= entry.projection.last_seq {
                return false;
            }
            // If another thread raced and advanced the cache past `base_seq`
            // (but below `env.seq`), drop the entry so the next read folds from SQLite.
            if existing.projection.last_seq > base_seq {
                entries.remove(session, 1);
                return false;
            }
        }
        let due = committed
            && entry.committed_seq == Some(entry.projection.last_seq)
            && entry.unpersisted >= self.snapshot_interval();
        if committed && entry.bytes > entries.budget && entries.pins.contains_key(&session) {
            entries.set_pinned_bytes(session, entry.bytes);
            entries.bytes += entry.bytes;
            if let Some(old) = entries.oversized.insert(session, entry) {
                entries.retire(&old, 1);
            }
            false
        } else {
            entries.insert(session, entry);
            due
        }
    }

    /// Transfer cache ownership, apply the tail outside the global mutex, and
    /// publish the updated projection.
    pub(crate) fn advance(
        &self,
        session: SessionId,
        mut prepared: PreparedFold,
        mut persisted_seq: u64,
        mut unpersisted: u64,
        tail: &[Envelope],
        committed_seq: Option<u64>,
    ) -> (Folded, u64, u64) {
        {
            let mut entries = self.entries();
            if Arc::ptr_eq(&prepared.reducers, &self.reducers())
                && let Some(entry) = entries.get(session)
                && Arc::ptr_eq(&entry.projection, &prepared.projection)
            {
                if prepared.tail.is_empty()
                    && !tail.iter().any(|env| env.seq.0 > entry.projection.last_seq)
                {
                    entry.committed_seq = committed_seq;
                    let persisted = entry.persisted_seq;
                    let unpersisted = entry.unpersisted;
                    return (prepared.finish(), persisted, unpersisted);
                }
                prepared.bytes = Some(entry.bytes);
                // The cache and prepared fold both own the same allocation.
                entries.remove(session, 2);
            }
        }
        let reducers = Arc::clone(&prepared.reducers);
        let mut bytes = prepared
            .bytes
            .unwrap_or_else(|| projection_size::projection_bytes(&prepared.projection));
        let applied = prepared.applied;
        let rebuilt = prepared.rebuilt;
        let mut projection = prepared.projection;
        apply_sized_tail(&mut projection, &mut bytes, &prepared.tail, &reducers);
        let queued_applied = apply_sized_tail(&mut projection, &mut bytes, tail, &reducers);
        let mut folded = Folded {
            projection,
            applied,
            rebuilt,
        };
        if rebuilt {
            persisted_seq = 0;
            unpersisted = 0;
        }
        unpersisted += applied + queued_applied;
        let mut entries = self.entries();
        if !Arc::ptr_eq(&reducers, &self.reducers()) {
            return (folded, persisted_seq, unpersisted);
        }
        if let Some(anchor) = prepared.missing_anchor
            && entries
                .get(session)
                .is_some_and(|entry| Arc::ptr_eq(&entry.projection, &anchor))
        {
            drop(anchor);
            entries.remove(session, 1);
            entries.set_pinned_bytes(session, 0);
        }
        if folded.projection.last_seq == 0 {
            if entries.get(session).is_none() {
                entries.set_pinned_bytes(session, 0);
            }
            return (folded, persisted_seq, unpersisted);
        }
        if let Some(existing) = entries.get(session)
            && existing.projection.last_seq >= folded.projection.last_seq
        {
            if existing.projection.last_seq == folded.projection.last_seq {
                existing.committed_seq = committed_seq;
            }
            folded.projection = Arc::clone(&existing.projection);
            folded.applied = 0;
            folded.rebuilt = false;
            return (folded, existing.persisted_seq, existing.unpersisted);
        }
        entries.insert(
            session,
            Entry {
                projection: Arc::clone(&folded.projection),
                persisted_seq,
                unpersisted,
                committed_seq,
                bytes,
            },
        );
        (folded, persisted_seq, unpersisted)
    }

    /// Apply `tail` on top of `prepared` without inserting or updating the cache.
    pub(crate) fn finish_without_caching(
        &self,
        prepared: PreparedFold,
        tail: &[Envelope],
    ) -> Folded {
        let reducers = Arc::clone(&prepared.reducers);
        let mut folded = prepared.finish();
        folded.applied =
            folded
                .applied
                .saturating_add(apply_tail(&mut folded.projection, tail, &reducers));
        folded
    }

    /// Drop every entry for `sessions` (e.g. a deleted session and its
    /// descendants); unknown sessions are ignored.
    pub(crate) fn remove_all(&self, sessions: impl IntoIterator<Item = SessionId>) {
        let mut entries = self.entries();
        for session in sessions {
            entries.remove(session, 1);
            if let Some(entry) = entries.oversized.remove(&session) {
                entries.retire(&entry, 1);
            }
            entries.set_pinned_bytes(session, 0);
        }
    }
}

fn apply_sized_tail(
    projection: &mut Arc<Projection>,
    bytes: &mut usize,
    tail: &[Envelope],
    reducers: &ProjectionReducerRegistry,
) -> u64 {
    if !tail.iter().any(|env| env.seq.0 > projection.last_seq) {
        return 0;
    }
    let old = Arc::as_ptr(projection);
    let projection = Arc::make_mut(projection);
    if !std::ptr::eq(old, projection) {
        // Clone can change capacities throughout the projection.
        *bytes = projection_size::projection_bytes(projection);
    }
    let mut applied = 0;
    for env in tail {
        if env.seq.0 > projection.last_seq {
            projection_size::apply(projection, bytes, env, reducers);
            applied += 1;
        }
    }
    applied
}

fn apply_tail(
    projection: &mut Arc<Projection>,
    tail: &[Envelope],
    reducers: &ProjectionReducerRegistry,
) -> u64 {
    let last_seq = projection.last_seq;
    if !tail.iter().any(|env| env.seq.0 > last_seq) {
        return 0;
    }
    let mut applied = 0_u64;
    let proj = Arc::make_mut(projection);
    for env in tail {
        if env.seq.0 > proj.last_seq {
            proj.apply_with(env, reducers);
            applied = applied.saturating_add(1);
        }
    }
    applied
}

fn seq_param(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

fn row_seq(row: &SqliteRow) -> Result<u64, StoreError> {
    let seq: i64 = row.try_get("seq")?;
    Ok(seq.max(0) as u64)
}

fn decode_row(row: &SqliteRow, session: SessionId) -> Result<Envelope, StoreError> {
    let ts_millis: i64 = row.try_get("ts")?;
    let payload: &str = row.try_get("payload")?;
    hya_proto::bench::phase::count(hya_proto::bench::phase::ROWS, 1);
    hya_proto::bench::phase::count(hya_proto::bench::phase::ROW_BYTES, payload.len() as u64);
    let event = crate::decode_event(payload, session, row_seq(row)? as i64)?;
    Ok(Envelope {
        seq: EventSeq(row_seq(row)?),
        ts_millis,
        event,
    })
}

/// The durable snapshot of `session`, when one exists under the running
/// reducer version and signature and decodes.
pub(crate) async fn load_snapshot(
    conn: &mut SqliteConnection,
    session: SessionId,
    expected_signature: &str,
) -> Result<Option<Projection>, StoreError> {
    let row = sqlx::query(
        "SELECT reducer_version, last_seq, payload FROM projection_snapshot WHERE session_id = ?",
    )
    .bind(session.storage_key())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let version: i64 = row.try_get("reducer_version")?;
    if version != i64::from(PROJECTION_REDUCER_VERSION) {
        return Ok(None);
    }
    let last_seq: i64 = row.try_get("last_seq")?;
    let payload: &[u8] = row.try_get("payload")?;
    hya_proto::bench::phase::count(
        hya_proto::bench::phase::SNAPSHOT_BYTES,
        payload.len() as u64,
    );
    match Projection::decode_snapshot_with(payload, expected_signature) {
        Ok(projection) if seq_param(projection.last_seq) == last_seq => Ok(Some(projection)),
        Ok(_) => Ok(None),
        Err(error) => {
            tracing::debug!(%session, "ignoring undecodable projection snapshot: {error}");
            Ok(None)
        }
    }
}

/// Fold `session`'s log onto `base`, or the whole log when `base` is absent,
/// empty, or no longer anchored in the log.
pub(crate) async fn fold(
    conn: &mut SqliteConnection,
    session: SessionId,
    base: Option<Arc<Projection>>,
    reducers: Arc<ProjectionReducerRegistry>,
) -> Result<PreparedFold, StoreError> {
    let key = session.storage_key();
    let base = base.filter(|base| base.last_seq > 0);
    if let Some(base) = &base {
        let from = base.last_seq;
        let mut anchored = false;
        let mut tail = Vec::new();
        let mut applied = 0_u64;
        {
            let mut rows = sqlx::query(
                "SELECT seq, ts, payload FROM event_log \
                 WHERE session_id = ? AND seq >= ? ORDER BY seq",
            )
            .bind(&key)
            .bind(seq_param(from))
            .fetch(&mut *conn);
            while let Some(row) = rows.try_next().await? {
                if !anchored {
                    if row_seq(&row)? != from {
                        break;
                    }
                    anchored = true;
                    continue;
                }
                let envelope = decode_row(&row, session)?;
                tail.push(envelope);
                applied += 1;
            }
        }
        if anchored {
            return Ok(PreparedFold {
                projection: Arc::clone(base),
                tail,
                reducers,
                applied,
                rebuilt: false,
                bytes: None,
                missing_anchor: None,
            });
        }
    }
    let mut projection = Projection::default();
    let mut applied = 0_u64;
    {
        let mut rows =
            sqlx::query("SELECT seq, ts, payload FROM event_log WHERE session_id = ? ORDER BY seq")
                .bind(&key)
                .fetch(&mut *conn);
        while let Some(row) = rows.try_next().await? {
            projection.apply_with(&decode_row(&row, session)?, &reducers);
            applied += 1;
        }
    }
    crate::projection_size::compact_projection_extensions(&mut projection);
    Ok(PreparedFold {
        projection: Arc::new(projection),
        tail: Vec::new(),
        reducers,
        applied,
        rebuilt: true,
        bytes: None,
        missing_anchor: base,
    })
}

/// Upsert a pre-encoded durable snapshot for `session` at `last_seq`.
///
/// Written only while the anchor event still exists, so a snapshot racing a
/// `delete_session` is a no-op. An older fold cannot replace a newer snapshot.
pub(crate) async fn persist_snapshot(
    conn: &mut SqliteConnection,
    session: SessionId,
    last_seq: u64,
    payload: &[u8],
) -> Result<bool, StoreError> {
    let key = session.storage_key();
    let last_seq = seq_param(last_seq);
    let result = sqlx::query(
        "INSERT INTO projection_snapshot (session_id, reducer_version, last_seq, payload) \
         SELECT ?1, ?2, ?3, ?4 \
         WHERE EXISTS (SELECT 1 FROM event_log WHERE seq = ?3 AND session_id = ?1) \
         ON CONFLICT(session_id) DO UPDATE SET \
             reducer_version = excluded.reducer_version, \
             last_seq = excluded.last_seq, \
             payload = excluded.payload
         WHERE excluded.last_seq >= projection_snapshot.last_seq",
    )
    .bind(key)
    .bind(i64::from(PROJECTION_REDUCER_VERSION))
    .bind(last_seq)
    .bind(payload)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() != 0)
}

/// Base for a fold inside a writer transaction: the in-process cache, else
/// the durable snapshot read through the same transaction.
pub(crate) async fn transaction_base(
    cache: &ProjectionCache,
    conn: &mut SqliteConnection,
    session: SessionId,
    expected_signature: &str,
) -> Result<Option<Arc<Projection>>, StoreError> {
    if let Some(base) = cache.get(session) {
        return Ok(Some(base.projection));
    }
    Ok(load_snapshot(conn, session, expected_signature)
        .await?
        .map(Arc::new))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use hya_proto::{Event, Projection, SessionId};

    use crate::{SessionStore, append_event_in_transaction, replay_projection};

    async fn titled(store: &SessionStore, session: SessionId) {
        store
            .append_event(
                session,
                &Event::SessionTitled {
                    session,
                    title: "x".repeat(4096),
                },
            )
            .await
            .unwrap();
        store.read_projection_shared(session).await.unwrap();
    }

    #[tokio::test]
    async fn idle_lru_evicts_before_reference_counted_pins() {
        let entry_bytes = super::projection_size::projection_bytes(&Projection::default()) + 4096;
        let budget = entry_bytes * 3;
        let store = SessionStore::connect_memory()
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(budget).unwrap());
        let [active, older, newer, incoming, last] = std::array::from_fn(|_| SessionId::new());
        titled(&store, active).await;
        let first = store.pin_projection(active);
        let second = store.pin_projection(active);
        drop(first);
        titled(&store, older).await;
        titled(&store, newer).await;
        assert!(
            store.projections.get(older).is_some(),
            "touch older before eviction"
        );
        titled(&store, incoming).await;
        assert!(store.projections.get(newer).is_none());
        assert!(store.projections.get(older).is_some());
        assert!(store.projections.get(active).is_some());
        drop(second);
        // Make active the least recently used idle entry.
        assert!(store.projections.get(older).is_some());
        assert!(store.projections.get(incoming).is_some());
        titled(&store, last).await;
        assert!(store.projections.get(active).is_none());
        assert_eq!(store.projection_cache_bytes(), budget);
    }

    #[tokio::test]
    async fn pinned_pressure_snapshots_unheld_lru_before_evicting() {
        let store = SessionStore::connect_memory()
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(10_000).unwrap());
        let [first, second, incoming] = std::array::from_fn(|_| SessionId::new());
        let pins = [first, second, incoming].map(|id| store.pin_projection(id));
        titled(&store, first).await;
        let held = store.read_projection_shared(first).await.unwrap();
        titled(&store, second).await;
        assert!(store.projections.entries().pinned.contains_key(&second));
        titled(&store, incoming).await;
        assert!(store.projection_cache_under_pressure());
        assert!(store.projection_cache_bytes() <= 10_000);
        let mut conn = store.read_pool.acquire().await.unwrap();
        assert!(
            super::load_snapshot(&mut conn, second, "")
                .await
                .unwrap()
                .is_some()
        );
        assert!(store.projections.get(second).is_none());
        assert!(store.projections.get(first).is_some());
        drop(conn);
        drop(held);
        assert_eq!(
            store
                .read_projection(incoming)
                .await
                .unwrap()
                .session
                .title
                .unwrap()
                .len(),
            4096
        );
        drop(pins);
        assert!(!store.projection_cache_under_pressure());
    }

    #[tokio::test]
    async fn retired_projection_versions_charge_budget_until_readers_drop() {
        let _file_store = crate::file_store_test_lock().await;
        let bytes = super::projection_size::projection_bytes(&Projection::default()) + 4096;
        let budget = 13 * bytes;
        let db = std::env::temp_dir().join(format!("hya-cow-{}/state.db", SessionId::new()));
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = SessionStore::connect(db.to_str().unwrap())
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(budget).unwrap());
        let session = SessionId::new();
        let _pin = store.pin_projection(session);
        titled(&store, session).await;
        let mut readers = Vec::new();
        for _ in 0..12 {
            readers.push(store.read_projection_shared(session).await.unwrap());
            store
                .append_event(
                    session,
                    &Event::SessionTitled {
                        session,
                        title: "y".repeat(4096),
                    },
                )
                .await
                .unwrap();
            assert_eq!(store.projection_cache_bytes(), bytes * (readers.len() + 1));
        }
        assert!(store.projection_cache_under_pressure());
        drop(readers);
        assert_eq!(store.projection_cache_bytes(), bytes);
        assert!(!store.projection_cache_under_pressure());
        drop(_pin);
        store.writer_pool.close().await;
        drop(store);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn sole_growing_pinned_projection_checkpoints_without_a_read() {
        let _file_store = crate::file_store_test_lock().await;
        let db = std::env::temp_dir().join(format!("hya-spill-{}/state.db", SessionId::new()));
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = SessionStore::connect(db.to_str().unwrap())
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(6_000).unwrap());
        let session = SessionId::new();
        let _pin = store.pin_projection(session);
        titled(&store, session).await;
        store
            .append_event(
                session,
                &Event::SessionTitled {
                    session,
                    title: "z".repeat(12_000),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let mut conn = store.read_pool.acquire().await.unwrap();
                if let Some(snapshot) = super::load_snapshot(&mut conn, session, "").await.unwrap()
                {
                    assert_eq!(snapshot.session.title.unwrap().len(), 12_000);
                    break;
                }
                tokio::task::yield_now().await;
            }
            while store.projection_cache_bytes() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(_pin);
        store.writer_pool.close().await;
        drop(store);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn releasing_waiting_pin_clears_stale_spill_demand() {
        let store = SessionStore::connect_memory()
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(6_000).unwrap());
        let active = SessionId::new();
        let waiting = SessionId::new();
        let _active = store.pin_projection(active);
        let pending = store.pin_projection(waiting);
        titled(&store, active).await;
        let held = store.read_projection_shared(active).await.unwrap();
        titled(&store, waiting).await;
        assert!(store.projections.needs_spill());
        drop(pending);
        drop(held);
        store
            .projections
            .spill_pinned(&store.writer_pool, crate::WRITE_TIMEOUT)
            .await;
        assert!(!store.projections.needs_spill());
        assert!(store.projections.get(active).is_some());
        let mut conn = store.read_pool.acquire().await.unwrap();
        assert!(
            super::load_snapshot(&mut conn, active, "")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn read_only_fold_purges_a_deleted_cached_pin() {
        let _file_store = crate::file_store_test_lock().await;
        let db =
            std::env::temp_dir().join(format!("hya-cache-delete-{}/state.db", SessionId::new()));
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let writer = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        let reader = SessionStore::connect_read_only(db.to_str().unwrap())
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(5_000).unwrap());
        let session = SessionId::new();
        let _pin = reader.pin_projection(session);
        titled(&writer, session).await;
        assert_eq!(
            reader
                .read_projection_shared(session)
                .await
                .unwrap()
                .last_seq,
            1
        );
        assert!(reader.projection_cache_under_pressure());
        assert!(writer.delete_session(session).await.unwrap());
        assert_eq!(
            reader
                .read_projection_shared(session)
                .await
                .unwrap()
                .last_seq,
            0
        );
        assert_eq!(reader.projection_cache_bytes(), 0);
        assert!(!reader.projection_cache_under_pressure());
        drop(_pin);
        writer.writer_pool.close().await;
        drop((reader, writer));
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    /// A fold inside a writer transaction starts from the cache and sees the
    /// transaction's own events, but a rolled-back event never reaches the
    /// cache that later reads start from.
    #[tokio::test]
    async fn transaction_fold_sees_own_events_without_poisoning_the_cache() {
        let store = SessionStore::connect_memory().await.unwrap();
        let session = SessionId::new();
        for title in ["one", "two", "three"] {
            store
                .append_event(
                    session,
                    &Event::SessionTitled {
                        session,
                        title: title.into(),
                    },
                )
                .await
                .unwrap();
        }
        let committed = store.read_projection(session).await.unwrap();
        assert!(
            store.projections.get(session).is_some(),
            "read warmed the cache"
        );

        let mut tx = store.begin_transaction().await.unwrap();
        append_event_in_transaction(
            &mut tx,
            session,
            Event::SessionTitled {
                session,
                title: "uncommitted".into(),
            },
        )
        .await
        .unwrap();
        let inside = replay_projection(&store.projections, &mut tx, session)
            .await
            .unwrap();
        assert_eq!(inside.session.title.as_deref(), Some("uncommitted"));
        tx.rollback().await.unwrap();

        assert_eq!(store.read_projection(session).await.unwrap(), committed);
        assert_eq!(
            store.read_projection(session).await.unwrap(),
            Projection::from_events(&store.replay(session).await.unwrap())
        );
    }

    #[tokio::test]
    async fn mark_persisted_never_reinserts_removed_or_stale_entry() {
        let store = SessionStore::connect_memory().await.unwrap();
        let session = SessionId::new();
        store
            .append_event(
                session,
                &Event::SessionTitled {
                    session,
                    title: "one".into(),
                },
            )
            .await
            .unwrap();
        let proj = store.read_projection(session).await.unwrap();
        let last_seq = proj.last_seq;
        let epoch = store.projections.reducers_epoch();

        // Removing the entry (e.g. unconfirmed raw tx release) prevents mark_persisted from inserting.
        store.projections.remove_all([session]);
        store.projections.mark_persisted(session, last_seq, epoch);
        assert!(
            store.projections.get(session).is_none(),
            "mark_persisted must never re-insert a removed cache entry"
        );

        // Warm at last_seq: mismatching sequence leaves counters untouched; matching resets unpersisted.
        let _ = store.read_projection(session).await.unwrap();
        store
            .projections
            .mark_persisted(session, last_seq + 1, epoch);
        assert_eq!(store.projections.get(session).unwrap().persisted_seq, 0);
        store.projections.mark_persisted(session, last_seq, epoch);
        let updated = store.projections.get(session).unwrap();
        assert_eq!(updated.persisted_seq, last_seq);
        assert_eq!(updated.unpersisted, 0);
    }
}
