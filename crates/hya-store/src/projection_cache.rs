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

mod cow;
mod transcript;

pub use transcript::{TranscriptChange, TranscriptChanges};

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use futures::TryStreamExt as _;
use hashlink::LinkedHashMap;
use hya_native_v3_wire::domain::{
    Envelope, EventSeq, PROJECTION_REDUCER_VERSION, Projection, ProjectionReducer,
    ProjectionReducerRegistry, SessionId,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row as _, SqliteConnection};

use crate::{
    StoreError, projection_size,
    stateful_reducer::{Registry, Sidecar, StatefulReducer, States, replace_tool_outputs},
};

/// Newly folded events after which a read persists a durable snapshot.
pub(crate) const DEFAULT_SNAPSHOT_INTERVAL: u64 = 1_024;

/// Default estimated projection heap budget (1.5 GiB per store).
pub const DEFAULT_PROJECTION_CACHE_BYTES: usize = 1_610_612_736;

/// Shared in-process projection cache (one per opened database).
pub(crate) struct ProjectionCache {
    entries: Mutex<Entries>,
    reducers: RwLock<Arc<ProjectionReducerRegistry>>,
    reducers_epoch: AtomicU64,
    stateful: RwLock<Arc<Registry>>,
    snapshot_interval: AtomicU64,
    spill: Arc<tokio::sync::Mutex<()>>,
    spill_requests: AtomicU64,
    #[cfg(test)]
    materialization_pause: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

struct Entry {
    sidecar: Option<Arc<Sidecar>>,
    charged_sidecar_bytes: usize,
    projection: Arc<Projection>,
    overlay: Option<Arc<cow::Overlay>>,
    view_bytes: usize,
    persisted_seq: u64,
    skipped_snapshot_seq: u64,
    unpersisted: u64,
    // None means no exact disk watermark. It is evicted with the projection.
    committed_seq: Option<u64>,
    bytes: usize,
}

impl Entry {
    fn sidecar_bytes(&self) -> usize {
        self.sidecar.as_ref().map_or(0, |sidecar| sidecar.bytes())
    }

    fn base(&self) -> Base {
        Base {
            sidecar: self.sidecar.clone(),
            projection: Arc::clone(&self.projection),
            persisted_seq: self.persisted_seq,
            unpersisted: self.unpersisted,
            bytes: Some(self.view_bytes),
        }
    }

    fn last_seq(&self) -> u64 {
        self.overlay
            .as_ref()
            .map_or(self.projection.last_seq, |overlay| overlay.last_seq())
    }

    fn snapshot_due(&self, interval: u64) -> bool {
        let seq = self.last_seq();
        let interval = if self.skipped_snapshot_seq == 0 {
            interval
        } else {
            interval.max(DEFAULT_SNAPSHOT_INTERVAL)
        };
        self.committed_seq == Some(seq)
            && seq > self.persisted_seq.max(self.skipped_snapshot_seq)
            && self.unpersisted >= interval
    }

    fn materialize(&mut self) {
        if let Some(overlay) = self.overlay.take() {
            let base = std::mem::take(&mut self.projection);
            self.projection = Arc::new(Arc::unwrap_or_clone(overlay).materialize(base));
            self.view_bytes = projection_size::projection_bytes(&self.projection);
            self.charged_sidecar_bytes = self.sidecar_bytes();
            self.bytes = self.view_bytes + self.charged_sidecar_bytes;
        }
    }

    fn apply(&mut self, env: &Envelope, reducers: &ProjectionReducerRegistry) {
        let shared = Arc::strong_count(&self.projection) > 1;
        if shared
            && (self.overlay.is_some()
                || !self.projection.session.messages.is_empty()
                || !self.projection.extensions.is_empty()
                || self.projection.session.revert.is_some())
        {
            let overlay = self
                .overlay
                .get_or_insert_with(|| Arc::new(cow::Overlay::new(&self.projection)));
            if Arc::make_mut(overlay).apply(&self.projection, env, reducers) {
                self.bytes = self.view_bytes + overlay.bytes();
                return;
            }
        }
        self.materialize();
        if shared
            && self.projection.session.messages.is_empty()
            && self.projection.extensions.is_empty()
            && self.projection.session.revert.is_none()
        {
            self.projection = Arc::new(cow::metadata(&self.projection));
            self.bytes = projection_size::projection_bytes(&self.projection);
        }
        let old = Arc::as_ptr(&self.projection);
        let projection = Arc::make_mut(&mut self.projection);
        if !std::ptr::eq(old, projection) {
            self.bytes = projection_size::projection_bytes(projection);
        }
        projection_size::apply(projection, &mut self.bytes, env, reducers);
        self.view_bytes = self.bytes;
    }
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
    transcript_journals: HashMap<SessionId, transcript::Journal>,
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
        self.retain_view(&entry.projection, entry.view_bytes, owned_refs);
        if let Some((view, bytes)) = entry
            .sidecar
            .as_ref()
            .and_then(|sidecar| sidecar.rendered())
        {
            self.retain_view(view, *bytes, 1);
        }
    }

    fn retain_view(&mut self, view: &Arc<Projection>, bytes: usize, owned_refs: usize) {
        if Arc::strong_count(view) > owned_refs {
            let key = Arc::as_ptr(view) as usize;
            if self
                .retained
                .insert(key, (Arc::downgrade(view), bytes))
                .is_none()
            {
                self.retained_bytes += bytes;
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
        for journal in self.transcript_journals.values_mut() {
            *journal = transcript::Journal::default();
        }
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
    pub(crate) sidecar: Option<Arc<Sidecar>>,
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
    sidecar: Option<Arc<Sidecar>>,
    stateful: Option<Arc<Registry>>,
    generation: Option<u64>,
}

impl PreparedFold {
    pub(crate) fn finish_isolated(
        mut self,
        session: SessionId,
    ) -> Result<Arc<Projection>, StoreError> {
        let Some(registry) = self.stateful else {
            return Ok(self.finish().projection);
        };
        let mut states = self
            .sidecar
            .as_ref()
            .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
        if !self.tail.is_empty() {
            let projection = Arc::make_mut(&mut self.projection);
            let mut bytes = projection_size::projection_bytes(projection);
            apply_stateful_tail(
                session,
                projection,
                &mut bytes,
                &mut states,
                &registry,
                &self.reducers,
                self.tail.iter(),
                None,
            )?;
        }
        states.view(&self.projection)
    }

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
            sidecar: None,
            projection: self.projection,
            applied: self.applied,
            rebuilt: self.rebuilt,
        }
    }
}

/// Result of folding a session log onto a base.
pub(crate) struct Folded {
    pub(crate) sidecar: Option<Arc<Sidecar>>,
    pub(crate) projection: Arc<Projection>,
    /// Events applied on top of the base (the whole log when `rebuilt`).
    pub(crate) applied: u64,
    /// The base was absent or its anchor was gone: the whole log was folded.
    pub(crate) rebuilt: bool,
}

impl Folded {
    pub(crate) fn into_base(self, persisted_seq: u64, unpersisted: u64) -> Base {
        Base {
            projection: self.projection,
            sidecar: self.sidecar,
            persisted_seq,
            unpersisted,
            bytes: None,
        }
    }
}

impl ProjectionCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(Entries {
                idle: LinkedHashMap::new(),
                pinned: LinkedHashMap::new(),
                pins: HashMap::new(),
                transcript_journals: HashMap::new(),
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
            stateful: RwLock::default(),
            snapshot_interval: AtomicU64::new(DEFAULT_SNAPSHOT_INTERVAL),
            spill: Arc::new(tokio::sync::Mutex::new(())),
            spill_requests: AtomicU64::new(0),
            #[cfg(test)]
            materialization_pause: Mutex::new(None),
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

    pub(crate) fn track_transcript(self: &Arc<Self>, session: SessionId) -> TranscriptChanges {
        self.entries()
            .transcript_journals
            .insert(session, transcript::Journal::default());
        TranscriptChanges {
            cache: Arc::clone(self),
            session,
            epoch: self.reducers_epoch(),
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
        let (session, view, epoch, reducers, oversized) = {
            let mut entries = self.entries();
            if let Some((&session, entry)) = entries.oversized.front() {
                (
                    session,
                    self.materialized(entry),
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
                if entry.persisted_seq == entry.last_seq() {
                    entries.remove(session, 1);
                    return true;
                }
                (
                    session,
                    self.materialized(entry),
                    self.reducers_epoch(),
                    self.reducers(),
                    false,
                )
            }
        };
        let base = self.finish_materialization(session, view, oversized);
        let last_seq = base.projection.last_seq;
        let payload = match self
            .render(session, &base)
            .and_then(|view| Ok(view.encode_snapshot_with(&self.signature(&reducers))?))
        {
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
        let projection = base.projection;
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
            entry.skipped_snapshot_seq = 0;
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

    pub(crate) fn stateful(&self) -> Arc<Registry> {
        self.stateful
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn signature(&self, reducers: &ProjectionReducerRegistry) -> String {
        self.stateful().signature(reducers.signature())
    }

    pub(crate) fn set_stateful_reducers(
        &self,
        reducers: Vec<Arc<dyn StatefulReducer>>,
    ) -> Result<(), StoreError> {
        let next = Registry::new(reducers)?;
        let mut entries = self.entries();
        let mut registry = self
            .stateful
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.clear();
        *registry = Arc::new(next);
        self.reducers_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    pub(crate) fn reducers(&self) -> Arc<ProjectionReducerRegistry> {
        Arc::clone(
            &self
                .reducers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn reducer_generation(&self) -> (Arc<ProjectionReducerRegistry>, u64) {
        let reducers = self
            .reducers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (Arc::clone(&reducers), self.reducers_epoch())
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

    fn materialized(&self, entry: &Entry) -> (Base, Option<Arc<cow::Overlay>>) {
        (entry.base(), entry.overlay.clone())
    }

    fn finish_materialization(
        &self,
        session: SessionId,
        (mut base, overlay): (Base, Option<Arc<cow::Overlay>>),
        oversized: bool,
    ) -> Base {
        let Some(overlay) = overlay else { return base };
        #[cfg(test)]
        {
            let pause = self
                .materialization_pause
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(pause) = pause {
                pause();
            }
        }
        let projection = Arc::new((*overlay).clone().materialize(base.projection));
        let bytes = projection_size::projection_bytes(&projection);
        let mut entries = self.entries();
        let current = if oversized {
            entries.oversized.get(&session)
        } else {
            entries.get(session).map(|entry| &*entry)
        };
        if current
            .and_then(|entry| entry.overlay.as_ref())
            .is_some_and(|current| Arc::ptr_eq(current, &overlay))
        {
            let mut entry = if oversized {
                let entry = entries
                    .oversized
                    .remove(&session)
                    .unwrap_or_else(|| unreachable!("checked entry exists"));
                entries.retire(&entry, 1);
                entry
            } else {
                entries
                    .remove(session, 1)
                    .unwrap_or_else(|| unreachable!("checked entry exists"))
            };
            entry.overlay = None;
            entry.projection = Arc::clone(&projection);
            entry.view_bytes = bytes;
            entry.charged_sidecar_bytes = entry.sidecar_bytes();
            entry.bytes = bytes + entry.charged_sidecar_bytes;
            base.persisted_seq = entry.persisted_seq;
            base.unpersisted = entry.unpersisted;
            if oversized {
                entries.bytes += entry.bytes;
                entries.set_pinned_bytes(session, entry.bytes);
                entries.oversized.insert(session, entry);
            } else {
                entries.insert(session, entry);
            }
        }
        base.projection = projection;
        base.bytes = Some(bytes);
        base
    }

    pub(crate) fn render(
        &self,
        session: SessionId,
        base: &Base,
    ) -> Result<Arc<Projection>, StoreError> {
        let Some(sidecar) = &base.sidecar else {
            return Ok(base.projection.clone());
        };
        let (view, initialized) = sidecar.view(&base.projection);
        if initialized {
            let mut entries = self.entries();
            if let Some(entry) = entries.get(session)
                && entry
                    .sidecar
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(sidecar, current))
            {
                let charged = sidecar.bytes();
                let delta = charged - entry.charged_sidecar_bytes;
                entry.charged_sidecar_bytes = charged;
                entry.bytes += delta;
                let bytes = entry.bytes;
                entries.bytes += delta;
                entries.set_pinned_bytes(session, bytes);
                let budget = entries.budget;
                entries.trim_idle(budget);
                if entries.total_bytes() > budget {
                    entries.request_spill(session, budget);
                }
            }
        }
        view
    }

    /// The cached base for `session`, if any.
    pub(crate) fn get(&self, session: SessionId) -> Option<Base> {
        let view = self.materialized(self.entries().get(session)?);
        Some(self.finish_materialization(session, view, false))
    }

    #[cfg(test)]
    pub(crate) fn verified_projection(
        &self,
        session: SessionId,
        queued_seq: u64,
    ) -> Option<Arc<Projection>> {
        self.verified_base(session, queued_seq)
            .map(|base| base.projection)
    }

    pub(crate) fn verified_base(&self, session: SessionId, queued_seq: u64) -> Option<Base> {
        let mut entries = self.entries();
        let entry = entries.get(session)?;
        let visible_seq = entry.committed_seq?.max(queued_seq);
        if entry.last_seq() != visible_seq {
            return None;
        }
        let view = self.materialized(entry);
        drop(entries);
        Some(self.finish_materialization(session, view, false))
    }

    pub(crate) fn is_checkpoint_candidate(
        &self,
        session: SessionId,
        projection: &Arc<Projection>,
        epoch: u64,
    ) -> bool {
        let mut entries = self.entries();
        self.reducers_epoch() == epoch
            && entries.get(session).is_some_and(|entry| {
                entry.last_seq() == projection.last_seq
                    && Arc::ptr_eq(&entry.projection, projection)
                    && entry.snapshot_due(self.snapshot_interval())
            })
    }

    // A periodic snapshot must describe committed rows only.
    pub(crate) fn periodic_snapshot(&self, session: SessionId) -> Option<(Base, u64)> {
        let mut entries = self.entries();
        let entry = entries.get(session)?;
        if entry.snapshot_due(self.snapshot_interval()) {
            let epoch = self.reducers_epoch();
            let view = self.materialized(entry);
            drop(entries);
            let base = self.finish_materialization(session, view, false);
            let mut entries = self.entries();
            if self.reducers_epoch() == epoch
                && entries.get(session).is_some_and(|entry| {
                    entry.last_seq() == base.projection.last_seq
                        && Arc::ptr_eq(&entry.projection, &base.projection)
                        && entry.snapshot_due(self.snapshot_interval())
                })
            {
                return Some((base, epoch));
            }
        }
        None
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

    /// Back off until another normal snapshot interval of events has arrived.
    pub(crate) fn mark_oversized_snapshot(&self, session: SessionId, seq: u64, epoch: u64) {
        let mut entries = self.entries();
        if self.reducers_epoch() == epoch
            && let Some(entry) = entries.get(session)
            && entry.last_seq() >= seq
            && seq > entry.persisted_seq.max(entry.skipped_snapshot_seq)
        {
            entry.skipped_snapshot_seq = seq;
            entry.unpersisted = 0;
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
            && entry.last_seq() == last_seq
        {
            entry.persisted_seq = last_seq;
            entry.skipped_snapshot_seq = 0;
            entry.unpersisted = 0;
        }
    }

    pub(crate) fn apply_envelopes<'a>(
        &self,
        events: impl Iterator<Item = (SessionId, &'a Envelope)>,
        committed: bool,
    ) -> Vec<SessionId> {
        let registry = self.stateful();
        if registry.is_empty() {
            return events
                .filter_map(|(session, env)| {
                    self.apply_envelope(session, env, committed)
                        .then_some(session)
                })
                .collect();
        }
        let mut sessions = BTreeMap::<_, Vec<_>>::new();
        for (session, event) in events {
            sessions.entry(session).or_default().push(event);
        }
        let mut due = Vec::new();
        for (session, envelopes) in sessions {
            let mut start = 0;
            while start < envelopes.len() {
                if let Some((owner, _)) = registry.route(envelopes[start]) {
                    let end = (start + 1..envelopes.len())
                        .find(|&i| {
                            registry.route(envelopes[i]).map(|(owner, _)| owner) != Some(owner)
                        })
                        .unwrap_or(envelopes.len());
                    if self.apply_envelope_batch(
                        session,
                        &envelopes[start..end],
                        committed,
                        &registry,
                    ) {
                        due.push(session);
                    }
                    start = end;
                } else {
                    if self.apply_envelope(session, envelopes[start], committed) {
                        due.push(session);
                    }
                    start += 1;
                }
            }
        }
        due
    }

    fn apply_envelope_batch(
        &self,
        session: SessionId,
        envelopes: &[&Envelope],
        committed: bool,
        registry: &Arc<Registry>,
    ) -> bool {
        let epoch = self.reducers_epoch();
        let reducers = self.reducers();
        let (mut entry, envelopes) = {
            let mut entries = self.entries();
            if self.reducers_epoch() != epoch || !Arc::ptr_eq(registry, &self.stateful()) {
                return false;
            }
            let Some(entry) = entries.get(session) else {
                return false;
            };
            let last = envelopes[envelopes.len() - 1].seq.0;
            if committed && let Some(seq) = &mut entry.committed_seq {
                *seq = (*seq).max(last);
            }
            let base_seq = entry.last_seq();
            let tail = &envelopes[envelopes.partition_point(|env| env.seq.0 <= base_seq)..];
            if tail.is_empty() {
                return committed && entry.snapshot_due(self.snapshot_interval());
            }
            (
                entries
                    .remove(session, 1)
                    .unwrap_or_else(|| unreachable!("checked entry exists")),
                tail,
            )
        };
        let base_seq = entry.last_seq();
        entry.materialize();
        let mut states = entry
            .sidecar
            .take()
            .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
        let mut changes = transcript::Journal::at(base_seq);
        let projection = Arc::make_mut(&mut entry.projection);
        let mut bytes = entry.view_bytes;
        if let Err(error) = apply_stateful_tail(
            session,
            projection,
            &mut bytes,
            &mut states,
            registry,
            &reducers,
            envelopes.iter().copied(),
            Some(&mut changes),
        ) {
            tracing::warn!(%session, %error, "cached reducer batch failed");
            return false;
        }
        entry.sidecar = Sidecar::new(states);
        entry.view_bytes = projection_size::projection_bytes(projection);
        entry.charged_sidecar_bytes = entry.sidecar_bytes();
        entry.bytes = entry.view_bytes + entry.charged_sidecar_bytes;
        entry.unpersisted += envelopes.len() as u64;
        let mut entries = self.entries();
        if self.reducers_epoch() != epoch || !Arc::ptr_eq(registry, &self.stateful()) {
            return false;
        }
        if let Some(existing) = entries.get(session) {
            if existing.last_seq() >= entry.last_seq() {
                return false;
            }
            if existing.last_seq() > base_seq {
                entries.remove(session, 1);
                return false;
            }
        }
        if let Some(journal) = entries.transcript_journals.get_mut(&session) {
            journal.extend(changes);
        }
        self.insert_applied(&mut entries, session, entry, committed)
    }

    /// Advance an active cached fold without holding the cache mutex while running reducers.
    /// RAM acknowledgements may also initialize a provisional fold from `SessionCreated`.
    pub(crate) fn apply_envelope(
        &self,
        session: SessionId,
        env: &Envelope,
        committed: bool,
    ) -> bool {
        let (reducers, epoch) = self.reducer_generation();
        let base = {
            let mut entries = self.entries();
            if let Some(entry) = entries.get(session) {
                if committed && let Some(seq) = &mut entry.committed_seq {
                    *seq = (*seq).max(env.seq.0);
                }
                if env.seq.0 <= entry.last_seq() {
                    return committed && entry.snapshot_due(self.snapshot_interval());
                }
                // Temporarily take ownership so `Arc::make_mut` avoids cloning when
                // no external reader holds an `Arc<Projection>`.
                entries.remove(session, 1)
            } else if !committed
                && matches!(
                    env.event,
                    hya_native_v3_wire::domain::Event::SessionCreated { .. }
                )
            {
                None
            } else {
                return false;
            }
        };
        let (mut entry, base_seq) = match base {
            Some(entry) => {
                let base_seq = entry.last_seq();
                (entry, base_seq)
            }
            None => {
                let projection = Arc::new(Projection::default());
                let bytes = projection_size::projection_bytes(&projection);
                (
                    Entry {
                        sidecar: None,
                        charged_sidecar_bytes: 0,
                        projection,
                        overlay: None,
                        view_bytes: bytes,
                        bytes,
                        persisted_seq: 0,
                        skipped_snapshot_seq: 0,
                        unpersisted: 0,
                        committed_seq: None,
                    },
                    0,
                )
            }
        };
        if let Some(sidecar) = entry.sidecar.take() {
            entry.bytes -= entry.charged_sidecar_bytes;
            entry.charged_sidecar_bytes = 0;
            entry.apply(env, &reducers);
            entry.sidecar = Sidecar::new(sidecar.states.clone());
            entry.charged_sidecar_bytes = entry.sidecar_bytes();
            entry.bytes += entry.charged_sidecar_bytes;
        } else {
            entry.apply(env, &reducers);
        }
        entry.unpersisted += 1;
        let mut entries = self.entries();
        if self.reducers_epoch() != epoch || !Arc::ptr_eq(&reducers, &self.reducers()) {
            return false;
        }
        if let Some(existing) = entries.get(session) {
            if existing.last_seq() >= entry.last_seq() {
                return false;
            }
            // If another thread raced and advanced the cache past `base_seq`
            // (but below `env.seq`), drop the entry so the next read folds from SQLite.
            if existing.last_seq() > base_seq {
                entries.remove(session, 1);
                return false;
            }
        }
        if let Some(journal) = entries.transcript_journals.get_mut(&session) {
            journal.record(base_seq, entry.last_seq(), &env.event);
        }
        self.insert_applied(&mut entries, session, entry, committed)
    }

    fn insert_applied(
        &self,
        entries: &mut Entries,
        session: SessionId,
        entry: Entry,
        committed: bool,
    ) -> bool {
        let due = committed && entry.snapshot_due(self.snapshot_interval());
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

    /// Fold off-lock, then check the writer epoch while holding the cache mutex.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn advance<'a>(
        &self,
        session: SessionId,
        prepared: PreparedFold,
        mut persisted_seq: u64,
        mut unpersisted: u64,
        tail: impl Iterator<Item = &'a Envelope>,
        committed_seq: Option<u64>,
        can_publish: impl Fn() -> bool,
    ) -> Result<(Folded, u64, u64, bool), StoreError> {
        let generation = prepared.generation;
        let mut sidecar = prepared.sidecar;
        let reducers = prepared.reducers;
        let mut bytes = prepared
            .bytes
            .unwrap_or_else(|| projection_size::projection_bytes(&prepared.projection));
        let mut projection = prepared.projection;
        if prepared.rebuilt {
            persisted_seq = 0;
            unpersisted = prepared.applied - prepared.tail.len() as u64;
        }
        let mut tail = tail.peekable();
        let mut transcript_changes = None;
        if !prepared.tail.is_empty() || tail.peek().is_some() {
            {
                let mut entries = self.entries();
                if !prepared.rebuilt && entries.transcript_journals.contains_key(&session) {
                    transcript_changes = Some(transcript::Journal::at(projection.last_seq));
                }
                if Arc::strong_count(&projection) == 2
                    && generation.is_none_or(|epoch| self.reducers_epoch() == epoch)
                    && can_publish()
                    && Arc::ptr_eq(&reducers, &self.reducers())
                    && entries.get(session).is_some_and(|entry| {
                        entry.overlay.is_none() && Arc::ptr_eq(&entry.projection, &projection)
                    })
                    && Arc::strong_count(&projection) == 2
                {
                    // The cache and this fold own the two references. Move the
                    // cache's reference out before mutating the unique view.
                    entries.remove(session, 2);
                }
            }
            let old = Arc::as_ptr(&projection);
            let current = Arc::make_mut(&mut projection);
            if !std::ptr::eq(old, current) {
                bytes = projection_size::projection_bytes(current);
            }
            if let Some(registry) = prepared.stateful {
                let mut states = sidecar
                    .as_ref()
                    .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
                let mut events: Vec<&Envelope> = prepared.tail.iter().collect();
                for envelope in tail {
                    events.push(envelope);
                }
                unpersisted += events.len() as u64;
                apply_stateful_tail(
                    session,
                    current,
                    &mut bytes,
                    &mut states,
                    &registry,
                    &reducers,
                    events.into_iter(),
                    transcript_changes.as_mut(),
                )?;
                sidecar = Sidecar::new(states);
            } else {
                let mut apply = |env: &Envelope| {
                    let from = current.last_seq;
                    projection_size::apply(current, &mut bytes, env, &reducers);
                    if let Some(changes) = &mut transcript_changes
                        && current.last_seq > from
                    {
                        changes.record(from, current.last_seq, &env.event);
                    }
                    unpersisted += 1;
                };
                prepared.tail.iter().for_each(&mut apply);
                tail.for_each(apply);
            }
        }
        let mut folded = Folded {
            projection,
            sidecar,
            applied: prepared.applied,
            rebuilt: prepared.rebuilt,
        };
        let mut entries = self.entries();
        if generation.is_some_and(|epoch| self.reducers_epoch() != epoch)
            || !can_publish()
            || !Arc::ptr_eq(&reducers, &self.reducers())
        {
            return Ok((folded, persisted_seq, unpersisted, false));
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
            return Ok((folded, persisted_seq, unpersisted, true));
        }
        if let Some(existing) = entries.get(session)
            && existing.last_seq() >= folded.projection.last_seq
        {
            if existing.last_seq() == folded.projection.last_seq {
                existing.committed_seq = committed_seq;
            }
            let view = self.materialized(existing);
            drop(entries);
            let base = self.finish_materialization(session, view, false);
            folded.projection = base.projection;
            folded.sidecar = base.sidecar;
            folded.applied = 0;
            folded.rebuilt = false;
            return Ok((folded, base.persisted_seq, base.unpersisted, true));
        }
        if let Some(journal) = entries.transcript_journals.get_mut(&session) {
            if let Some(changes) = transcript_changes {
                journal.extend(changes);
            } else if folded.rebuilt {
                *journal = transcript::Journal::at(folded.projection.last_seq);
            }
        }
        let charged_sidecar_bytes = folded.sidecar.as_ref().map_or(0, |sidecar| sidecar.bytes());
        entries.insert(
            session,
            Entry {
                charged_sidecar_bytes,
                projection: Arc::clone(&folded.projection),
                sidecar: folded.sidecar.clone(),
                overlay: None,
                view_bytes: bytes,
                persisted_seq,
                skipped_snapshot_seq: 0,
                unpersisted,
                committed_seq,
                bytes: bytes + charged_sidecar_bytes,
            },
        );
        Ok((folded, persisted_seq, unpersisted, true))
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
    hya_native_v3_wire::domain::bench::phase::count(
        hya_native_v3_wire::domain::bench::phase::ROWS,
        1,
    );
    hya_native_v3_wire::domain::bench::phase::count(
        hya_native_v3_wire::domain::bench::phase::ROW_BYTES,
        payload.len() as u64,
    );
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
    hya_native_v3_wire::domain::bench::phase::count(
        hya_native_v3_wire::domain::bench::phase::SNAPSHOT_BYTES,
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

pub(crate) async fn load_base(
    conn: &mut SqliteConnection,
    session: SessionId,
    signature: &str,
    registry: &Registry,
) -> Result<Option<Base>, StoreError> {
    let Some(mut projection) = load_snapshot(conn, session, signature).await? else {
        return Ok(None);
    };
    let sidecar = if registry.is_empty() {
        None
    } else {
        Sidecar::new(States::restore(registry, session, &mut projection)?)
    };
    Ok(Some(Base {
        sidecar,
        persisted_seq: projection.last_seq,
        unpersisted: 0,
        projection: Arc::new(projection),
        bytes: None,
    }))
}

/// Fold `session`'s log onto `base`, or the whole log when `base` is absent,
/// empty, or no longer anchored in the log.
pub(crate) async fn fold(
    conn: &mut SqliteConnection,
    session: SessionId,
    base: Option<Arc<Projection>>,
    reducers: Arc<ProjectionReducerRegistry>,
) -> Result<PreparedFold, StoreError> {
    fold_with_states(conn, session, base, reducers, None, None).await
}

pub(crate) async fn fold_with_states(
    conn: &mut SqliteConnection,
    session: SessionId,
    base: Option<Arc<Projection>>,
    reducers: Arc<ProjectionReducerRegistry>,
    sidecar: Option<Arc<Sidecar>>,
    stateful: Option<(Arc<Registry>, u64)>,
) -> Result<PreparedFold, StoreError> {
    let generation = stateful.as_ref().map(|(_, epoch)| *epoch);
    let stateful = stateful
        .map(|(registry, _)| registry)
        .filter(|registry| !registry.is_empty());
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
                sidecar,
                stateful,
                generation,
            });
        }
    }
    let mut projection = Projection::default();
    let mut tail = Vec::new();
    let mut applied = 0_u64;
    {
        let mut rows =
            sqlx::query("SELECT seq, ts, payload FROM event_log WHERE session_id = ? ORDER BY seq")
                .bind(&key)
                .fetch(&mut *conn);
        while let Some(row) = rows.try_next().await? {
            let env = decode_row(&row, session)?;
            if stateful.is_some() {
                tail.push(env);
            } else {
                projection.apply_with(&env, &reducers);
            }
            applied += 1;
        }
    }
    crate::projection_size::compact_projection_extensions(&mut projection);
    Ok(PreparedFold {
        projection: Arc::new(projection),
        tail,
        reducers,
        applied,
        rebuilt: true,
        bytes: None,
        missing_anchor: base,
        sidecar: None,
        stateful,
        generation,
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

pub(crate) fn historical_view(
    session: SessionId,
    through_seq: EventSeq,
    events: &[Envelope],
    registry: &Registry,
    reducers: &ProjectionReducerRegistry,
) -> Result<Arc<Projection>, StoreError> {
    let mut projection = Projection::default();
    let mut bytes = projection_size::projection_bytes(&projection);
    let mut states = Arc::default();
    apply_stateful_tail(
        session,
        &mut projection,
        &mut bytes,
        &mut states,
        registry,
        reducers,
        events
            .iter()
            .take_while(|event| event.seq.0 <= through_seq.0),
        None,
    )?;
    states.view(&Arc::new(projection))
}

#[allow(clippy::too_many_arguments)]
fn apply_stateful_tail<'a>(
    session: SessionId,
    projection: &mut Projection,
    bytes: &mut usize,
    states: &mut Arc<States>,
    stateful: &Registry,
    reducers: &ProjectionReducerRegistry,
    events: impl Iterator<Item = &'a Envelope>,
    mut journal: Option<&mut transcript::Journal>,
) -> Result<(), StoreError> {
    let mut events = events.peekable();
    let mut batch = Vec::new();
    while let Some(event) = events.next() {
        let from = projection.last_seq;
        if event.seq.0 <= from {
            continue;
        }
        let Some((owner, route)) = stateful.route(event) else {
            projection_size::apply(projection, bytes, event, reducers);
            if let Some(journal) = &mut journal {
                journal.record(from, projection.last_seq, &event.event);
            }
            continue;
        };
        batch.push(event);
        while batch.len() < crate::STATEFUL_REDUCER_BATCH_EVENTS
            && let Some(next) =
                events.next_if(|next| stateful.route(next).map(|(owner, _)| owner) == Some(owner))
        {
            batch.push(next);
        }
        for event in &batch {
            let from = projection.last_seq;
            if stateful.owns(owner) && reducers.get(owner).is_none() {
                projection.last_seq = event.seq.0;
            } else {
                projection_size::apply(projection, bytes, event, reducers);
            }
            if let Some(journal) = &mut journal {
                journal.record(from, projection.last_seq, &event.event);
            }
        }
        let overrides = States::apply(states, session, route, &batch)?;
        batch.clear();
        if !overrides.is_empty() {
            replace_tool_outputs(
                projection,
                &mut projection_size::ProjectionHeapDelta::default(),
                overrides,
            );
            *bytes = projection_size::projection_bytes(projection);
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use hya_native_v3_wire::domain::{Event, Projection, SessionId};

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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dirty_materialization_leaves_unrelated_cache_reads_available() {
        use super::{Entry, Envelope, EventSeq, ProjectionCache, projection_size};
        use std::sync::Arc;

        let cache = Arc::new(ProjectionCache::new());
        let [dirty, other] = [SessionId::new(), SessionId::new()];
        let base = Arc::new(Projection {
            last_seq: 1,
            extensions: std::collections::BTreeMap::from([(
                "shared".into(),
                serde_json::json!("old"),
            )]),
            ..Projection::default()
        });
        let bytes = projection_size::projection_bytes(&base);
        for session in [dirty, other] {
            cache.entries().insert(
                session,
                Entry {
                    projection: Arc::clone(&base),
                    sidecar: None,
                    charged_sidecar_bytes: 0,
                    overlay: None,
                    view_bytes: bytes,
                    persisted_seq: 0,
                    skipped_snapshot_seq: 0,
                    unpersisted: 0,
                    committed_seq: Some(1),
                    bytes,
                },
            );
        }
        let update = move |seq, title: &str| Envelope {
            seq: EventSeq(seq),
            ts_millis: 1,
            event: hya_native_v3_wire::domain::Event::SessionTitled {
                session: dirty,
                title: title.into(),
            },
        };
        cache.apply_envelope(dirty, &update(2, "dirty"), true);
        let (entered, running) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        *cache.materialization_pause.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            paused.recv().unwrap();
        }));
        let read = tokio::task::spawn_blocking({
            let cache = Arc::clone(&cache);
            move || cache.verified_projection(dirty, 0).unwrap()
        });
        running.await.unwrap();
        let concurrent = tokio::task::spawn_blocking({
            let cache = Arc::clone(&cache);
            move || {
                assert_eq!(cache.verified_projection(other, 0).unwrap().last_seq, 1);
                cache.apply_envelope(dirty, &update(3, "newer"), true);
            }
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), concurrent).await;
        resume.send(()).unwrap();
        result
            .expect("unrelated read and write completed during materialization")
            .unwrap();
        assert_eq!(read.await.unwrap().last_seq, 2);
        assert_eq!(cache.verified_projection(dirty, 0).unwrap().last_seq, 3);
    }
}
