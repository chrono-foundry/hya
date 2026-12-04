//! Ordered append queue and single writer task for bounded synchronous commits.
//!
//! File-backed read-write stores route appends through one writer task running
//! bounded groups of submissions in `BEGIN IMMEDIATE` transactions, with event
//! sequence numbers assigned in writer order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, Projection, SessionId, now_millis};
use sqlx::{Connection as _, Row as _, Sqlite, SqlitePool, Transaction};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};

use crate::StoreError;
use crate::durable_write::{DurableWrite, MutationKind, WriteResult, insert_blobs};
use crate::projection_cache::{Folded, PreparedFold, ProjectionCache};
use crate::session_placement::PlacementFeed;
use crate::wal::{self, WalCheckpointer};

/// Maximum wait for opening and migrating a file-backed store before falling back to memory.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time with an active write and no SQLite commit progress before degrading.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum wait for bounded store reads regardless of write health.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum wait for the append queue to drain to disk on process exit.
pub const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

// A healthy administrative transaction can hold the barrier longer than a
// caller's configured stall limit for a writer group.
const RAW_BARRIER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_GROUP_OPS: usize = 256;
static APPEND_SQL: LazyLock<[String; MAX_GROUP_OPS.ilog2() as usize + 1]> = LazyLock::new(|| {
    std::array::from_fn(|power| {
        let mut sql = String::from(
            "INSERT INTO event_log (seq, session_id, payload, ts) VALUES (?, ?, ?, ?)",
        );
        for _ in 1..(1 << power) {
            sql.push_str(", (?, ?, ?, ?)");
        }
        sql
    })
});
const RETRY_BASE: Duration = Duration::from_millis(25);
const RETRY_MAX: Duration = Duration::from_millis(250);

/// Outcome of draining the append queue when a store-owning command exits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExitDrainReport {
    /// No degradation or fallback occurred; all writes were already on disk.
    Clean,
    /// The store degraded during the run, then flushed every queued op before exit.
    Recovered {
        /// Database file path.
        path: PathBuf,
        /// First storage fault or timeout reason recorded during the run.
        reason: String,
    },
    /// Unflushed events or blobs remained queued at exit (timed out or halted).
    Unpersisted {
        /// Database file path.
        path: PathBuf,
        /// Number of unpersisted event rows remaining in the queue.
        events: u64,
        /// Total bytes of unpersisted event JSON payloads and queued blobs.
        bytes: u64,
        /// Primary reason persistence stopped or timed out.
        reason: String,
    },
    /// Opening the requested path failed or timed out, so the process ran in memory.
    InMemoryFallback {
        /// Requested database path.
        path: PathBuf,
        /// Number of in-memory event rows created during the run (`None` if querying failed).
        events: Option<u64>,
        /// Total bytes of in-memory event JSON payloads and blobs (`None` if querying failed).
        bytes: Option<u64>,
        /// Reason opening fell back to memory.
        reason: String,
    },
}

impl ExitDrainReport {
    /// Format a single stderr status line when the store experienced degradation,
    /// loss, or an in-memory fallback. Returns `None` for [`Self::Clean`].
    #[must_use]
    pub fn format_stderr_line(&self) -> Option<String> {
        match self {
            Self::Clean => None,
            Self::Recovered { path, reason } => Some(format!(
                "hya: store {} recovered after storage fault ({reason}); all events persisted",
                path.display()
            )),
            Self::Unpersisted {
                path,
                events,
                bytes,
                reason,
            } => Some(format!(
                "hya: store {} left {events} event(s) ({bytes} bytes, blobs included) unpersisted at exit: {reason}",
                path.display()
            )),
            Self::InMemoryFallback {
                path,
                events,
                bytes,
                reason,
            } => {
                let counts = match (events, bytes) {
                    (Some(events), Some(bytes)) => {
                        format!("{events} event(s), {bytes} bytes, blobs included")
                    }
                    _ => "unknown event/byte count".to_string(),
                };
                Some(format!(
                    "hya: store {} ran in memory; nothing was persisted ({counts}): {reason}",
                    path.display()
                ))
            }
        }
    }
}

/// Current durability health of a [`crate::SessionStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreHealth {
    /// Reads and appends commit synchronously to the backing database.
    Healthy,
    /// Storage is stalled, or writes acknowledged from memory are still uncommitted.
    Degraded {
        /// First fault or timeout reason that triggered degradation.
        reason: String,
    },
}

/// Admission limits for ordinary file-backed appends. The interactive reserve is separate.
#[derive(Clone, Copy, Debug)]
pub struct WriteQueueConfig {
    /// Maximum admitted bulk batches, including the active write.
    pub max_queue_ops: NonZeroU16,
    /// Byte budget for bulk event JSON and blobs. An oversized batch consumes the entire budget.
    pub max_queue_bytes: NonZeroU32,
}

impl Default for WriteQueueConfig {
    fn default() -> Self {
        Self {
            max_queue_ops: const { NonZeroU16::new(256).unwrap() },
            max_queue_bytes: const { NonZeroU32::new(8 * 1024 * 1024).unwrap() },
        }
    }
}

/// Point-in-time queue metrics for a file-backed read-write store.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WriteQueueMetrics {
    /// Batches enqueued or executing, across both lanes.
    pub depth: usize,
    /// Actual event JSON and blob bytes, including any oversized batch.
    pub queued_bytes: usize,
    /// Bytes charged to the two admission budgets.
    pub charged_bytes: usize,
    /// Time from submission to writer selection for the last selected batch.
    pub last_wait: Duration,
    /// Number of cold raw writer barriers requested.
    pub raw_tx_requests: u64,
    /// Time spent waiting for raw writer barriers, including cancelled requests.
    pub raw_tx_wait: Duration,
    /// Completed writer groups and time spent processing them.
    pub writer_groups: u64,
    /// Elapsed time from successful writer acquisition through commit.
    pub writer_time: Duration,
    /// Completed guarded/mutation/snapshot operations, including rejected guards.
    pub durable_ops: u64,
    /// Snapshot upserts executed after grouping by session.
    pub snapshot_upserts: u64,
    /// Time spent on non-event work within durable submissions, including savepoints.
    pub auxiliary_time: Duration,
    /// Time spent checking guarded appends and writing their events and blobs.
    pub guarded_time: Duration,
    /// Portion of auxiliary time spent on fences for fence-only appends.
    pub fence_time: Duration,
    /// Portion of auxiliary time spent on guards and claims in guarded batches.
    pub batch_guard_time: Duration,
    /// Portion of auxiliary time spent writing file blobs in guarded appends.
    pub guarded_blob_time: Duration,
    /// Portion of auxiliary time spent executing standalone bundle-state mutations.
    pub bundle_state_time: Duration,
    /// Portion of auxiliary time spent executing standalone bundle-claim mutations.
    pub bundle_claim_time: Duration,
    /// Portion of auxiliary time spent executing snapshot upserts.
    pub snapshot_time: Duration,
    /// Whether the queue reports degraded durability.
    pub degraded: bool,
}

pub(super) struct QueuedOp {
    durable: Option<DurableWrite>,
    blobs: Vec<(SessionId, String, Vec<u8>)>,
    pub(super) events: Vec<(SessionId, Envelope, String)>,
}

type Ack = oneshot::Sender<Result<WriteResult, StoreError>>;

struct QueueEntry {
    op: Arc<QueuedOp>,
    cache_applied: bool,
    waiter: Option<Ack>,
    submitted_at: Instant,
    bytes: usize,
    _op_budget: OwnedSemaphorePermit,
    byte_budget: OwnedSemaphorePermit,
}

impl QueueEntry {
    fn acknowledge(&mut self, committed: bool, mut result: WriteResult) {
        if let Some(tx) = self.waiter.take().filter(|tx| !tx.is_closed()) {
            if self.op.durable.is_none() && result.envelopes.is_empty() {
                result.envelopes = if committed && let Some(op) = Arc::get_mut(&mut self.op) {
                    op.events.drain(..).map(|(_, env, _)| env).collect()
                } else {
                    self.op
                        .events
                        .iter()
                        .map(|(_, env, _)| env.clone())
                        .collect()
                };
            }
            let _ = tx.send(Ok(result));
        }
    }
}

const INTERACTIVE_OPS: usize = 4;
const INTERACTIVE_BYTES: u32 = 64 * 1024;
const INTERACTIVE_BURST: usize = INTERACTIVE_OPS;

struct ByteCount(usize);

impl io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct SnapshotBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for SnapshotBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let needed = self.bytes.len() + buf.len();
        if needed > self.limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if needed > self.bytes.capacity() {
            let capacity = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// An admission can fail or be cancelled before the writer takes ownership.
// Notify after capacity is returned, without taking QueueState from Drop.
struct AdmissionPermit<'a> {
    permit: Option<OwnedSemaphorePermit>,
    wake: Option<&'a Notify>,
}

impl AdmissionPermit<'_> {
    fn enqueue(mut self) -> OwnedSemaphorePermit {
        self.wake = None;
        let Some(permit) = self.permit.take() else {
            unreachable!("admission acquired its permit");
        };
        permit
    }
}

impl Drop for AdmissionPermit<'_> {
    fn drop(&mut self) {
        drop(self.permit.take());
        if let Some(wake) = self.wake {
            wake.notify_one();
        }
    }
}

struct LaneBudget {
    ops: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    max_bytes: u32,
    max_ops: usize,
}

impl LaneBudget {
    fn new(ops: usize, bytes: u32) -> Self {
        // Tokio caps the number of permits below u32::MAX on 32-bit hosts.
        let max_bytes = bytes.min(Semaphore::MAX_PERMITS as u32);
        Self {
            ops: Arc::new(Semaphore::new(ops)),
            bytes: Arc::new(Semaphore::new(max_bytes as usize)),
            max_bytes,
            max_ops: ops,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileIdentity {
    fn read(path: &Path) -> Result<Self, StoreError> {
        let meta = std::fs::metadata(path).map_err(|err| StoreError::from(sqlx::Error::Io(err)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            Ok(Self {})
        }
    }
}

struct SnapshotRequest {
    seq: u64,
    reducers_epoch: u64,
    waiter: Option<Ack>,
}

#[derive(Default)]
struct QueueState {
    next_seq: u64,
    raw_tx_waiters: usize,
    raw_tx_active: bool,
    pending_snapshots: HashMap<SessionId, Option<SnapshotRequest>>,
    snapshot_in_flight: Option<(SessionId, u64, u64)>,
    // This single staging slot has a separate bulk-sized byte limit.
    snapshot_ready: Option<(Arc<QueuedOp>, Option<Ack>)>,
    degraded: Option<String>,
    acknowledge_in_ram: bool,
    ever_degraded: Option<String>,
    flush_halted: Option<String>,
    identity_halted: Option<String>,
    // A group containing guarded events assigns all its sequences in SQLite order.
    dynamic_active: bool,
    // Active group and any numbered, RAM-acknowledged tail.
    publishing: bool,
    publishing_events: bool,
    acknowledged_tail: Arc<Vec<Arc<QueuedOp>>>,
    acknowledged_seq: HashMap<SessionId, u64>,
    queue: VecDeque<QueueEntry>,
    bulk: VecDeque<QueueEntry>,
    interactive: VecDeque<QueueEntry>,
    interactive_streak: usize,
    last_wait: Duration,
    metrics: WriteQueueMetrics,
}

impl QueueState {
    fn refresh_acknowledged_tail(&mut self) {
        let tail = Arc::make_mut(&mut self.acknowledged_tail);
        tail.clear();
        self.acknowledged_seq.clear();
        for entry in self.queue.iter().filter(|entry| entry.cache_applied) {
            tail.push(Arc::clone(&entry.op));
            self.acknowledged_seq.extend(
                entry
                    .op
                    .events
                    .iter()
                    .map(|(session, env, _)| (*session, env.seq.0)),
            );
        }
    }

    fn schedule_snapshots(&mut self, sessions: impl IntoIterator<Item = SessionId>, limit: usize) {
        for session in sessions {
            if self.pending_snapshots.len() == limit {
                break;
            }
            self.pending_snapshots.entry(session).or_insert(None);
        }
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.bulk.is_empty() && self.interactive.is_empty()
    }

    fn is_drained(&self) -> bool {
        self.is_empty()
            && self.pending_snapshots.is_empty()
            && self.snapshot_ready.is_none()
            && self.snapshot_in_flight.is_none()
    }

    fn raw_can_start(&self) -> bool {
        !self.raw_tx_active && self.queue.is_empty() && self.raw_has_priority()
    }

    fn raw_has_priority(&self) -> bool {
        self.bulk.is_empty()
            && (self.interactive.is_empty() || self.interactive_streak == INTERACTIVE_BURST)
    }

    fn halt_error(&self) -> Option<StoreError> {
        self.flush_halted
            .as_ref()
            .map(|reason| StoreError::StoreDegraded {
                reason: reason.clone(),
            })
    }

    fn entries(&self) -> impl Iterator<Item = &QueueEntry> {
        self.queue.iter().chain(&self.bulk).chain(&self.interactive)
    }

    fn interactive_next(&self) -> bool {
        !self.interactive.is_empty()
            && (self.bulk.is_empty() || self.interactive_streak < INTERACTIVE_BURST)
    }

    fn take_next(&mut self) -> Option<QueueEntry> {
        let entry = if self.interactive_next() {
            self.interactive_streak = (self.interactive_streak + 1).min(INTERACTIVE_BURST);
            self.interactive.pop_front()?
        } else {
            let entry = self.bulk.pop_front()?;
            self.interactive_streak = 0;
            entry
        };
        self.last_wait = entry.submitted_at.elapsed();
        Some(entry)
    }
}

fn number_entry(next_seq: &mut u64, entry: &mut QueueEntry) {
    let Some(op) = Arc::get_mut(&mut entry.op) else {
        unreachable!("unnumbered queue entries own their payload");
    };
    for (_, env, _) in &mut op.events {
        *next_seq += 1;
        env.seq = EventSeq(*next_seq);
        env.ts_millis = now_millis();
    }
}

struct Inner {
    db_path: PathBuf,
    db_identity: FileIdentity,
    identity_halted: AtomicBool,
    writer_pool: SqlitePool,
    wal: Arc<WalCheckpointer>,
    projections: Arc<ProjectionCache>,
    placements: Arc<PlacementFeed>,
    write_timeout: Duration,
    bulk_budget: LaneBudget,
    interactive_budget: LaneBudget,
    shutdown: Notify,
    state: Mutex<QueueState>,
    // Serializes RAM and durable cache publication, independently of admission.
    cache_publish: Mutex<()>,
    // Bumped at both edges of publication and before deleting/invalidating entries.
    projection_epoch: AtomicU64,
    #[cfg(test)]
    snapshot_encodes: AtomicU64,
    wake: Notify,
    queue_progress: Notify,
}

impl Inner {
    async fn reserve_admission(
        &self,
        permits: &Arc<Semaphore>,
        count: u32,
    ) -> Result<AdmissionPermit<'_>, StoreError> {
        let mut admission = AdmissionPermit {
            permit: None,
            wake: Some(&self.wake),
        };
        admission.permit = Some(
            Arc::clone(permits)
                .acquire_many_owned(count)
                .await
                .map_err(|_| {
                    self.state()
                        .halt_error()
                        .unwrap_or_else(|| sqlx::Error::WorkerCrashed.into())
                })?,
        );
        Ok(admission)
    }

    fn projection_epoch(&self) -> u64 {
        self.projection_epoch.load(Ordering::Acquire)
    }

    fn fence_projections(&self) {
        self.projection_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn state(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct DropStop(Arc<Inner>);

/// Active raw-transaction barrier held by [`crate::StoreTransaction`].
pub(crate) struct RawTxGuard {
    inner: Arc<Inner>,
    active: bool,
    waiting_since: Option<Instant>,
    touched: HashSet<SessionId>,
}

impl RawTxGuard {
    pub(crate) fn record_session(&mut self, session: SessionId) {
        self.touched.insert(session);
    }

    pub(crate) fn purge_deleted(&self, sessions: &[SessionId]) {
        if !sessions.is_empty() {
            let mut st = self.inner.state();
            self.inner.fence_projections();
            let mut requests = Vec::new();
            let mut ready = None;
            for session in sessions {
                requests.extend(st.pending_snapshots.remove(session).flatten());
                if st
                    .snapshot_in_flight
                    .is_some_and(|(id, _, _)| id == *session)
                {
                    st.snapshot_in_flight = None;
                    ready = st.snapshot_ready.take();
                }
            }
            drop(st);
            drop((requests, ready));
            self.inner.projections.remove_all(sessions.iter().copied());
        }
    }

    pub(crate) fn finish_commit(
        mut self,
        committed: &[(SessionId, Envelope)],
        deleted: &[SessionId],
    ) {
        if !committed.is_empty() {
            {
                let mut st = self.inner.state();
                self.inner.fence_projections();
                st.publishing_events = true;
                for (_, env) in committed {
                    st.next_seq = st.next_seq.max(env.seq.0);
                }
            }
            let due = self
                .inner
                .projections
                .apply_envelopes(committed.iter().map(|(session, env)| (*session, env)), true);
            let mut st = self.inner.state();
            st.schedule_snapshots(due, self.inner.bulk_budget.max_ops);
            st.publishing_events = false;
            self.inner.fence_projections();
            for (_, envelope) in committed {
                self.inner.placements.event(envelope);
            }
        }
        self.inner.placements.deleted(deleted);
        self.touched.clear();
        if !self.inner.wal.needs_truncate() {
            self.inner
                .projections
                .kick_spill(&self.inner.writer_pool, self.inner.write_timeout);
        }
    }

    // The single writer connection processes the dropped transaction's rollback
    // before this read. The barrier still prevents queue sequence assignment.
    pub(crate) async fn resolve_commit(
        self,
        committed: &[(SessionId, Envelope)],
        deleted: &[SessionId],
    ) -> Result<bool, StoreError> {
        let Some((session, last)) = committed.last() else {
            return Ok(false);
        };
        let result = run_with_timeout("resolve_raw_commit", self.inner.write_timeout, async {
            let row = sqlx::query("SELECT session_id, payload, ts FROM event_log WHERE seq = ?")
                .bind(last.seq.0 as i64)
                .fetch_optional(&self.inner.writer_pool)
                .await?;
            let Some(row) = row else {
                return Ok(false);
            };
            let matches = row.try_get::<Vec<u8>, _>(0)? == session.storage_key()
                && row.try_get::<i64, _>(2)? == last.ts_millis
                && serde_json::from_str::<Event>(&row.try_get::<String, _>(1)?)? == last.event;
            if matches {
                Ok(true)
            } else {
                Err(StoreError::InvalidEvent(format!(
                    "conflicting raw commit at sequence {}",
                    last.seq.0
                )))
            }
        })
        .await;
        match result {
            Ok(true) => {
                self.finish_commit(committed, deleted);
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(error) => {
                let mut st = self.inner.state();
                halt_flusher_locked(&self.inner, &mut st, &error.to_string());
                Err(error)
            }
        }
    }
}

impl Drop for RawTxGuard {
    fn drop(&mut self) {
        let mut st = self.inner.state();
        if let Some(start) = self.waiting_since {
            st.metrics.raw_tx_wait += start.elapsed();
        }
        if self.active {
            if !self.touched.is_empty() {
                self.inner.fence_projections();
                st.publishing_events = true;
                drop(st);
                self.inner
                    .projections
                    .invalidate_watermarks(self.touched.drain());
                st = self.inner.state();
                st.publishing_events = false;
                self.inner.fence_projections();
            }
            st.raw_tx_active = false;
            st.interactive_streak = 0;
        } else {
            st.raw_tx_waiters -= 1;
        }
        self.inner.queue_progress.notify_waiters();
        self.inner.wake.notify_one();
    }
}

/// Publication epochs and acknowledged queued tail captured before the SQLite fold.
pub(crate) struct FoldSnapshot {
    pub(crate) was_degraded: bool,
    epoch: u64,
    publishing_events: bool,
    pre_tail: Arc<Vec<Arc<QueuedOp>>>,
}

/// Outcome of publishing a prepared disk fold against queue state.
pub(crate) enum FoldOutcome {
    Cached {
        folded: Folded,
        persisted_seq: u64,
        unpersisted: u64,
        allow_snapshot: bool,
    },
    Uncached {
        folded: Folded,
        persisted_seq: u64,
        unpersisted: u64,
    },
}

impl Drop for DropStop {
    fn drop(&mut self) {
        self.0.shutdown.notify_one();
        self.0.wal.stop();
    }
}

/// Ordered append-queue handle shared by every [`crate::SessionStore`] clone.
#[derive(Clone)]
pub(crate) struct WriteQueue(Arc<DropStop>);

impl WriteQueue {
    /// Initialize high-water sequence state and start the single writer task.
    pub(crate) async fn start(
        db_path: PathBuf,
        writer_pool: SqlitePool,
        projections: Arc<ProjectionCache>,
        placements: Arc<PlacementFeed>,
        write_timeout: Duration,
        config: WriteQueueConfig,
        wal: Arc<WalCheckpointer>,
    ) -> Result<Self, StoreError> {
        let id_path = db_path.clone();
        let (db_identity, wal_bytes) = crate::run_on_detached_thread(move || {
            let identity = FileIdentity::read(&id_path)?;
            let mut wal_path = id_path.into_os_string();
            wal_path.push("-wal");
            let bytes = match std::fs::metadata(wal_path) {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(sqlx::Error::Io(error).into()),
            };
            Ok((identity, bytes))
        })
        .await?;
        wal.initialize(wal_bytes).await?;
        let next_seq = read_disk_high_water(&writer_pool).await?;
        let inner = Arc::new(Inner {
            db_path,
            db_identity,
            identity_halted: AtomicBool::new(false),
            writer_pool,
            wal,
            projections,
            placements,
            write_timeout,
            bulk_budget: LaneBudget::new(
                config.max_queue_ops.get().into(),
                config.max_queue_bytes.get(),
            ),
            interactive_budget: LaneBudget::new(INTERACTIVE_OPS, INTERACTIVE_BYTES),
            shutdown: Notify::new(),
            state: Mutex::new(QueueState {
                next_seq,
                ..Default::default()
            }),
            cache_publish: Mutex::new(()),
            projection_epoch: AtomicU64::new(0),
            #[cfg(test)]
            snapshot_encodes: AtomicU64::new(0),
            wake: Notify::new(),
            queue_progress: Notify::new(),
        });
        inner.wal.start();
        let writer = Arc::clone(&inner);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = writer.shutdown.notified() => {}
                _ = run_writer_task(&writer) => {}
            }
        });
        Ok(Self(Arc::new(DropStop(inner))))
    }

    pub(crate) fn wal_needs_truncate(&self) -> bool {
        self.0.0.wal.needs_truncate()
    }

    pub(crate) fn write_timeout(&self) -> Duration {
        self.0.0.write_timeout
    }

    pub(crate) fn health(&self) -> StoreHealth {
        match &self.0.0.state().degraded {
            Some(reason) => StoreHealth::Degraded {
                reason: reason.clone(),
            },
            None => StoreHealth::Healthy,
        }
    }

    pub(crate) fn metrics(&self) -> WriteQueueMetrics {
        let st = self.0.0.state();
        let mut metrics = WriteQueueMetrics {
            last_wait: st.last_wait,
            degraded: st.degraded.is_some(),
            ..st.metrics
        };
        for entry in st.entries() {
            metrics.depth += 1;
            metrics.queued_bytes += entry.bytes;
            metrics.charged_bytes += entry.byte_budget.num_permits();
        }
        metrics
    }

    #[cfg(test)]
    pub(crate) fn cached_projection(&self, session: SessionId) -> Option<Arc<Projection>> {
        self.cached_base(session).map(|base| base.projection)
    }

    pub(crate) fn cached_base(&self, session: SessionId) -> Option<crate::projection_cache::Base> {
        let inner = &self.0.0;
        let st = inner.state();
        if inner.identity_halted.load(Ordering::Acquire)
            || st.publishing_events
            || st.flush_halted.is_some()
        {
            return None;
        }
        let queued_seq = st.acknowledged_seq.get(&session).copied().unwrap_or(0);
        let epoch = inner.projection_epoch();
        drop(st);
        let projection = inner.projections.verified_base(session, queued_seq)?;
        (inner.projection_epoch() == epoch).then_some(projection)
    }

    // Disk faults retain the degraded-mode fallback to the last cached view.
    pub(crate) fn degraded_cached_base(
        &self,
        session: SessionId,
    ) -> Option<crate::projection_cache::Base> {
        let inner = &self.0.0;
        let st = inner.state();
        if st.degraded.is_none() || st.publishing_events {
            return None;
        }
        let epoch = inner.projection_epoch();
        drop(st);
        let base = inner.projections.get(session)?;
        (inner.projection_epoch() == epoch).then_some(base)
    }

    pub(crate) fn is_degraded(&self) -> bool {
        self.0.0.state().degraded.is_some()
    }

    /// Verify the database file still holds its opened identity before allowing a disk read.
    ///
    /// Once a file-identity failure has halted disk access, every disk read refuses with
    /// [`StoreError::StoreDegraded`] instead of reading a replacement file.
    pub(crate) fn check_disk_readable(&self) -> Result<(), StoreError> {
        let inner = &self.0.0;
        {
            let st = inner.state();
            if let Some(reason) = &st.identity_halted {
                return Err(StoreError::StoreDegraded {
                    reason: reason.clone(),
                });
            }
        }
        if let Err(fault) = verify_file_identity(&inner.db_path, inner.db_identity) {
            match fault {
                IdentityFault::Halted(reason) => {
                    let mut st = inner.state();
                    let reason = halt_identity_locked(inner, &mut st, &reason).to_owned();
                    drop(st);
                    acknowledge_degraded(inner);
                    return Err(StoreError::StoreDegraded { reason });
                }
                // Transient metadata errors (e.g. EACCES, EIO) do not permanently halt disk reads.
                IdentityFault::Transient(_) => {}
            }
        }
        Ok(())
    }

    /// Wait up to `timeout` for queued appends to flush to disk, returning an
    /// exit durability summary for stderr reporting. Returns immediately when
    /// flushing is permanently halted.
    pub(crate) async fn drain_for_exit(&self, timeout: Duration) -> ExitDrainReport {
        let inner = &self.0.0;
        inner.wake.notify_one();
        let deadline = Instant::now() + timeout;
        loop {
            let notified = inner.queue_progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let empty_ever_degraded = {
                let st = inner.state();
                if st.is_drained() && st.flush_halted.is_none() {
                    Some(st.ever_degraded.clone())
                } else if let Some(reason) = st.flush_halted.clone() {
                    let (events, bytes) = queued_unpersisted_totals(&st);
                    return ExitDrainReport::Unpersisted {
                        path: inner.db_path.clone(),
                        events,
                        bytes,
                        reason,
                    };
                } else {
                    None
                }
            };
            if let Some(ever_degraded) = empty_ever_degraded {
                return check_empty_drain_identity(inner, ever_degraded);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() || tokio::time::timeout(rem, notified).await.is_err() {
                let empty_ever_degraded = {
                    let st = inner.state();
                    if st.is_drained() && st.flush_halted.is_none() {
                        Some(st.ever_degraded.clone())
                    } else {
                        let (events, bytes) = queued_unpersisted_totals(&st);
                        let reason = st
                            .flush_halted
                            .clone()
                            .or_else(|| st.degraded.clone())
                            .or_else(|| st.ever_degraded.clone())
                            .unwrap_or_else(|| format!("exit drain timed out after {timeout:?}"));
                        return ExitDrainReport::Unpersisted {
                            path: inner.db_path.clone(),
                            events,
                            bytes,
                            reason,
                        };
                    }
                };
                if let Some(ever_degraded) = empty_ever_degraded {
                    return check_empty_drain_identity(inner, ever_degraded);
                }
            }
        }
    }

    /// Wait for queued appends ahead to complete, then acquire an exclusive writer tx and guard.
    pub(crate) async fn acquire_raw_transaction(
        &self,
    ) -> Result<(sqlx::Transaction<'static, sqlx::Sqlite>, RawTxGuard), StoreError> {
        let inner = &self.0.0;
        let started = Instant::now();
        let mut guard = {
            let mut st = inner.state();
            st.raw_tx_waiters += 1;
            st.metrics.raw_tx_requests += 1;
            RawTxGuard {
                inner: Arc::clone(inner),
                active: false,
                waiting_since: Some(started),
                touched: HashSet::new(),
            }
        };
        loop {
            let notified = inner.queue_progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let ready = {
                let mut st = inner.state();
                if let Some(reason) = st.flush_halted.as_ref().or(st.degraded.as_ref()) {
                    return Err(StoreError::StoreDegraded {
                        reason: reason.clone(),
                    });
                }
                if st.raw_can_start() {
                    st.raw_tx_waiters -= 1;
                    st.raw_tx_active = true;
                    guard.active = true;
                    guard.waiting_since = None;
                    st.metrics.raw_tx_wait += started.elapsed();
                }
                guard.active
            };
            if ready {
                break;
            }
            // The writer monitors its active head. A healthy backlog may take
            // arbitrarily long to drain as long as the head keeps committing.
            notified.await;
        }
        if let Err(fault) = verify_file_identity(&inner.db_path, inner.db_identity) {
            let reason = match fault {
                IdentityFault::Halted(reason) => {
                    let mut st = inner.state();
                    halt_identity_locked(inner, &mut st, &reason).to_owned()
                }
                // Keep queue state clean: the barrier drained the queue, so no
                // writer task run will wake up to clear `degraded` before later raw txs.
                IdentityFault::Transient(reason) => sanitize_reason(&reason),
            };
            return Err(StoreError::StoreDegraded { reason });
        }
        let tx = run_with_timeout("begin_transaction", inner.write_timeout, async {
            let conn = inner.writer_pool.acquire().await?;
            inner.wal.prepare_write(false).await?;
            Transaction::begin(conn, Some("BEGIN IMMEDIATE".into()))
                .await
                .map_err(StoreError::from)
        })
        .await?;
        if let Some(error) = inner.state().halt_error() {
            return Err(error);
        }
        Ok((tx, guard))
    }

    /// Keep the acknowledged tail alive while a tree replay takes its SQL snapshot.
    pub(super) fn acknowledged_batches(&self) -> Vec<Arc<QueuedOp>> {
        let tail = Arc::clone(&self.0.0.state().acknowledged_tail);
        (*tail).clone()
    }

    /// Snapshot acknowledged queued envelopes for `session` strictly after `after` in submission order.
    pub(crate) fn queued_envelopes_for(&self, session: SessionId, after: u64) -> Vec<Envelope> {
        let tail = Arc::clone(&self.0.0.state().acknowledged_tail);
        tail.iter()
            .flat_map(|op| &op.events)
            .filter(|(id, env, _)| *id == session && env.seq.0 > after)
            .map(|(_, env, _)| env.clone())
            .collect()
    }

    /// Return whether the acknowledged queue holds at least one event for `session`.
    pub(crate) fn has_queued_event(&self, session: SessionId) -> bool {
        self.0.0.state().acknowledged_seq.contains_key(&session)
    }

    /// Return the latest acknowledged queued blob content for `(session, hash)`, if any.
    pub(crate) fn queued_blob(&self, session: SessionId, hash: &str) -> Option<Vec<u8>> {
        let st = self.0.0.state();
        st.queue
            .iter()
            .rev()
            .filter(|entry| entry.cache_applied)
            .flat_map(|entry| entry.op.blobs.iter().rev())
            .find(|(s, h, _)| *s == session && h == hash)
            .map(|(_, _, content)| content.clone())
    }

    /// Snapshot `hash -> size` across acknowledged queued blobs for `session`.
    pub(crate) fn queued_blob_sizes(&self, session: SessionId) -> HashMap<String, u64> {
        let st = self.0.0.state();
        let mut sizes = HashMap::new();
        for entry in st.queue.iter().filter(|entry| entry.cache_applied) {
            for (s, hash, content) in &entry.op.blobs {
                if *s == session {
                    sizes
                        .entry(hash.clone())
                        .or_insert_with(|| u64::try_from(content.len()).unwrap_or(u64::MAX));
                }
            }
        }
        sizes
    }

    /// Capture queue state and any acknowledged queued tail for `session` before a disk fold.
    pub(crate) fn begin_fold(&self) -> FoldSnapshot {
        let inner = &self.0.0;
        let st = inner.state();
        let timing = hya_native_v3_wire::domain::bench::phase::start();
        let snapshot = FoldSnapshot {
            was_degraded: st.degraded.is_some(),
            epoch: inner.projection_epoch(),
            publishing_events: st.publishing_events,
            pre_tail: Arc::clone(&st.acknowledged_tail),
        };
        drop(st);
        hya_native_v3_wire::domain::bench::phase::end(
            hya_native_v3_wire::domain::bench::phase::FOLD_LOCKED,
            timing,
        );
        snapshot
    }

    /// Fold a stable disk view and its acknowledged RAM tail before checking publication.
    pub(crate) fn finish_fold(
        &self,
        session: SessionId,
        snapshot: FoldSnapshot,
        prepared: PreparedFold,
        persisted_seq: u64,
        unpersisted: u64,
    ) -> Result<FoldOutcome, StoreError> {
        let inner = &self.0.0;
        let committed_seq = prepared.final_seq();
        let tail = snapshot
            .pre_tail
            .iter()
            .flat_map(|op| &op.events)
            .filter(|(id, env, _)| *id == session && env.seq.0 > committed_seq)
            .map(|(_, env, _)| env);
        let (folded, persisted_seq, unpersisted, published) = inner.projections.advance(
            session,
            prepared,
            persisted_seq,
            unpersisted,
            tail,
            Some(committed_seq),
            || !snapshot.publishing_events && inner.projection_epoch() == snapshot.epoch,
        )?;
        Ok(if published {
            FoldOutcome::Cached {
                folded,
                persisted_seq,
                unpersisted,
                allow_snapshot: !snapshot.was_degraded,
            }
        } else {
            FoldOutcome::Uncached {
                folded,
                persisted_seq,
                unpersisted,
            }
        })
    }

    /// Submit one bulk blob+event append batch.
    pub(crate) fn check_payload_bytes(&self, bytes: usize) -> Result<(), StoreError> {
        let ceiling = self.0.0.wal.ceiling();
        if bytes as u64 >= ceiling {
            return Err(StoreError::WalPayloadTooLarge { ceiling });
        }
        Ok(())
    }

    pub(crate) async fn submit(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
    ) -> Result<Vec<Envelope>, StoreError> {
        let submit_t = hya_native_v3_wire::domain::bench::phase::start();
        let result = self
            .submit_inner(blobs, events, false, None, 0)
            .await
            .map(|result| result.envelopes);
        hya_native_v3_wire::domain::bench::phase::end(
            hya_native_v3_wire::domain::bench::phase::SUBMIT,
            submit_t,
        );
        result
    }

    /// Submit one event using the reserved interactive lane.
    pub(crate) async fn submit_interactive(
        &self,
        session: SessionId,
        event: Event,
    ) -> Result<Vec<Envelope>, StoreError> {
        self.submit_inner(Vec::new(), vec![(session, event)], true, None, 0)
            .await
            .map(|result| result.envelopes)
    }

    pub(super) async fn submit_durable(
        &self,
        op: DurableWrite,
        bytes: usize,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
    ) -> Result<WriteResult, StoreError> {
        self.submit_inner(blobs, events, false, Some(op), bytes)
            .await
    }

    /// Request a checkpoint of the latest eligible cached view.
    pub(super) async fn request_snapshot(
        &self,
        session: SessionId,
        projection: &Arc<Projection>,
        reducers_epoch: u64,
    ) -> Result<(), StoreError> {
        let inner = &self.0.0;
        if !inner
            .projections
            .is_checkpoint_candidate(session, projection, reducers_epoch)
        {
            return Ok(());
        }
        let (receiver, previous) = {
            let mut st = inner.state();
            if let Some(error) = st.halt_error() {
                return Err(error);
            }
            if st.snapshot_in_flight.is_some_and(|(id, seq, epoch)| {
                id == session && epoch == reducers_epoch && seq >= projection.last_seq
            }) || st
                .pending_snapshots
                .get(&session)
                .and_then(Option::as_ref)
                .is_some_and(|request| {
                    request.reducers_epoch == reducers_epoch && request.seq >= projection.last_seq
                })
            {
                return Ok(());
            }
            if !st.pending_snapshots.contains_key(&session)
                && st.pending_snapshots.len() >= inner.bulk_budget.max_ops
            {
                return Ok(());
            }
            let (waiter, receiver) = if st.is_empty()
                && !st.raw_tx_active
                && st.raw_tx_waiters == 0
                && st.degraded.is_none()
            {
                let (tx, rx) = oneshot::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let previous = st
                .pending_snapshots
                .insert(
                    session,
                    Some(SnapshotRequest {
                        seq: projection.last_seq,
                        reducers_epoch,
                        waiter,
                    }),
                )
                .flatten();
            (receiver, previous)
        };
        if let Some(waiter) = previous.and_then(|request| request.waiter) {
            let _ = waiter.send(Ok(WriteResult::default()));
        }
        inner.wake.notify_one();
        if let Some(rx) = receiver {
            rx.await
                .map_err(|_| StoreError::from(sqlx::Error::WorkerCrashed))??;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn persist_snapshot(
        &self,
        session: SessionId,
        seq: u64,
        payload: Vec<u8>,
    ) -> Result<(), StoreError> {
        let inner = &self.0.0;
        let epoch = inner.projections.reducers_epoch();
        if let Some(Some(rx)) = enqueue_snapshot(inner, session, seq, epoch, payload) {
            rx.await
                .map_err(|_| StoreError::from(sqlx::Error::WorkerCrashed))??;
        }
        Ok(())
    }

    async fn submit_inner(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
        durable: Option<DurableWrite>,
        auxiliary_bytes: usize,
    ) -> Result<WriteResult, StoreError> {
        if durable.is_none() && blobs.is_empty() && events.is_empty() {
            return Ok(WriteResult::default());
        }
        let submitted_at = Instant::now();
        let inner = &self.0.0;
        let budget = if interactive {
            &inner.interactive_budget
        } else {
            &inner.bulk_budget
        };
        let op_budget = inner.reserve_admission(&budget.ops, 1).await?;
        // Measure before allocating serialized payloads so byte waiters keep
        // only their input events and blobs.
        let mut count = ByteCount(
            auxiliary_bytes
                + blobs
                    .iter()
                    .map(|(_, _, content)| content.len())
                    .sum::<usize>(),
        );
        for (_, event) in &events {
            crate::validate_event_for_append(event)?;
            serde_json::to_writer(&mut count, event)?;
        }
        let bytes = count.0;
        let hash_bytes: usize = blobs.iter().map(|(_, hash, _)| hash.len()).sum();
        self.check_payload_bytes(bytes.saturating_add(hash_bytes))?;
        let charge = bytes.clamp(1, budget.max_bytes as usize) as u32;
        let byte_budget = inner.reserve_admission(&budget.bytes, charge).await?;
        let mut serialized = Vec::with_capacity(events.len());
        for (session, event) in events {
            let payload = serde_json::to_string(&event)?;
            let env = Envelope {
                seq: EventSeq(0),
                ts_millis: 0,
                event,
            };
            serialized.push((session, env, payload));
        }

        let (tx, rx) = oneshot::channel();
        let op = Arc::new(QueuedOp {
            durable,
            blobs,
            events: serialized,
        });
        run_with_timeout("write_queue_raw_barrier", RAW_BARRIER_TIMEOUT, async {
            loop {
                let notified = inner.queue_progress.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut st = inner.state();
                    if let Some(error) = st.halt_error() {
                        return Err(error);
                    }
                    if let Some(reason) = &st.degraded
                        && op.durable.is_some()
                    {
                        return Err(StoreError::StoreDegraded {
                            reason: reason.clone(),
                        });
                    }
                    if interactive || (!st.raw_tx_active && st.raw_tx_waiters == 0) {
                        let entry = QueueEntry {
                            op,
                            waiter: Some(tx),
                            cache_applied: false,
                            submitted_at,
                            bytes,
                            _op_budget: op_budget.enqueue(),
                            byte_budget: byte_budget.enqueue(),
                        };
                        if interactive {
                            st.interactive.push_back(entry);
                        } else {
                            st.bulk.push_back(entry);
                        }
                        let acknowledge_in_ram = st.acknowledge_in_ram;
                        drop(st);
                        if acknowledge_in_ram {
                            acknowledge_degraded(inner);
                        }
                        return Ok(());
                    }
                }
                notified.await;
            }
        })
        .await?;
        inner.wake.notify_one();
        rx.await
            .map_err(|_| StoreError::from(sqlx::Error::WorkerCrashed))?
    }
}

fn sanitize_reason(reason: &str) -> String {
    reason.replace(['\n', '\r'], " ").trim().to_string()
}

fn estimated_wal_footprint(entry: &QueueEntry) -> u64 {
    const PER_ROW_WAL_OVERHEAD: u64 = 4096;
    let hash_bytes: usize = entry.op.blobs.iter().map(|(_, hash, _)| hash.len()).sum();
    let rows = (entry.op.blobs.len() + entry.op.events.len()) as u64;
    let payload = (entry.bytes + hash_bytes) as u64;
    payload
        .saturating_mul(2)
        .saturating_add(rows.saturating_mul(PER_ROW_WAL_OVERHEAD))
}

fn acknowledge_degraded(inner: &Inner) {
    // A submitting task can publish RAM acknowledgements while the writer is
    // awaiting SQLite. Other submitters only enqueue while that fold runs.
    let Ok(publication) = inner.cache_publish.try_lock() else {
        return;
    };
    let mut st = inner.state();
    loop {
        if !st.acknowledge_in_ram || st.dynamic_active || st.raw_tx_active {
            break;
        }
        while let Some(mut entry) = st.take_next() {
            if entry.op.durable.is_some() {
                finish_snapshot(&mut st, &entry.op, true);
                if let Some(tx) = entry.waiter {
                    let Some(reason) = st.degraded.as_ref() else {
                        unreachable!("RAM acknowledgements require degradation");
                    };
                    let _ = tx.send(Err(StoreError::StoreDegraded {
                        reason: reason.clone(),
                    }));
                }
                continue;
            }
            number_entry(&mut st.next_seq, &mut entry);
            st.queue.push_back(entry);
        }
        let ceiling = inner.wal.ceiling() / 2;
        let ready: Vec<_> = st
            .queue
            .iter()
            .filter(|entry| entry.op.durable.is_none())
            .take_while(|entry| estimated_wal_footprint(entry) < ceiling)
            .filter(|entry| !entry.cache_applied)
            .map(|entry| (Arc::clone(&entry.op), entry.waiter.is_some()))
            .collect();
        if ready.is_empty() {
            break;
        }
        st.publishing = true;
        st.publishing_events = true;
        inner.fence_projections();
        drop(st);
        let acks: Vec<_> = ready
            .into_iter()
            .map(|(op, waiter)| {
                inner.projections.apply_envelopes(
                    op.events.iter().map(|(session, env, _)| (*session, env)),
                    false,
                );
                let envelopes = if waiter {
                    op.events.iter().map(|(_, env, _)| env.clone()).collect()
                } else {
                    Vec::new()
                };
                (
                    op,
                    WriteResult {
                        envelopes,
                        ..WriteResult::default()
                    },
                )
            })
            .collect();
        st = inner.state();
        let mut entries = st.queue.iter_mut();
        for (op, result) in acks {
            let Some(entry) = entries.find(|entry| Arc::ptr_eq(&op, &entry.op)) else {
                unreachable!("RAM publication owns the numbered queue prefix");
            };
            for (_, envelope, _) in &op.events {
                inner.placements.event(envelope);
            }
            entry.cache_applied = true;
            entry.acknowledge(false, result);
        }
        st.refresh_acknowledged_tail();
        st.publishing = false;
        st.publishing_events = false;
        inner.fence_projections();
    }
    drop(publication);
    drop(st);
    inner.queue_progress.notify_waiters();
    inner.wake.notify_one();
}

fn degrade_locked(inner: &Inner, st: &mut QueueState, reason: &str) {
    let msg = sanitize_reason(reason);
    st.degraded.get_or_insert_with(|| msg.clone());
    st.ever_degraded.get_or_insert(msg);
    if !st.raw_tx_active {
        st.acknowledge_in_ram = true;
    }
    inner.queue_progress.notify_waiters();
}

fn halt_flusher_locked(inner: &Inner, st: &mut QueueState, reason: &str) {
    let reason = st
        .flush_halted
        .get_or_insert_with(|| sanitize_reason(reason))
        .clone();
    degrade_locked(inner, st, &reason);
    // An active raw transaction owns sequence assignment. Its waiting interactive
    // writes cannot be numbered or acknowledged after the halt.
    if st.raw_tx_active {
        for entry in st.interactive.drain(..) {
            if let Some(tx) = entry.waiter {
                let _ = tx.send(Err(StoreError::StoreDegraded {
                    reason: reason.clone(),
                }));
            }
        }
    }
    for budget in [&inner.bulk_budget, &inner.interactive_budget] {
        budget.ops.close();
        budget.bytes.close();
    }
}

fn halt_identity_locked<'a>(inner: &Inner, st: &'a mut QueueState, reason: &str) -> &'a str {
    inner.identity_halted.store(true, Ordering::Release);
    halt_flusher_locked(inner, st, reason);
    st.identity_halted
        .get_or_insert_with(|| sanitize_reason(reason))
}

fn empty_drain_ok_report(inner: &Inner, ever_degraded: Option<String>) -> ExitDrainReport {
    match ever_degraded {
        Some(reason) => ExitDrainReport::Recovered {
            path: inner.db_path.clone(),
            reason,
        },
        None => ExitDrainReport::Clean,
    }
}

fn check_empty_drain_identity(inner: &Inner, ever_degraded: Option<String>) -> ExitDrainReport {
    match verify_file_identity(&inner.db_path, inner.db_identity) {
        Ok(()) | Err(IdentityFault::Transient(_)) => empty_drain_ok_report(inner, ever_degraded),
        Err(IdentityFault::Halted(reason)) => {
            let mut st = inner.state();
            let (events, bytes) = queued_unpersisted_totals(&st);
            halt_identity_locked(inner, &mut st, &reason);
            let reason = st
                .flush_halted
                .clone()
                .unwrap_or_else(|| sanitize_reason(&reason));
            ExitDrainReport::Unpersisted {
                path: inner.db_path.clone(),
                events,
                bytes,
                reason,
            }
        }
    }
}

enum IdentityFault {
    Halted(String),
    Transient(String),
}

fn verify_file_identity(path: &Path, expected: FileIdentity) -> Result<(), IdentityFault> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if meta.dev() != expected.dev || meta.ino() != expected.ino {
                    return Err(IdentityFault::Halted(format!(
                        "database file {} was replaced (device/inode changed)",
                        path.display()
                    )));
                }
            }
            #[cfg(not(unix))]
            let _ = expected;
            if meta.len() == 0 {
                return Err(IdentityFault::Halted(format!(
                    "database file {} was truncated to 0 bytes",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) => {
            let reason = format!(
                "database file {} is missing or inaccessible: {err}",
                path.display()
            );
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) {
                Err(IdentityFault::Halted(reason))
            } else {
                Err(IdentityFault::Transient(reason))
            }
        }
    }
}

fn queued_unpersisted_totals(st: &QueueState) -> (u64, u64) {
    let mut events: u64 = 0;
    let mut bytes: u64 = 0;
    for entry in st.entries() {
        events = events.saturating_add(entry.op.events.len() as u64);
        bytes = bytes.saturating_add(entry.bytes as u64);
    }
    if let Some((op, _)) = &st.snapshot_ready
        && let Some(DurableWrite::Snapshot { payload, .. }) = &op.durable
    {
        bytes = bytes.saturating_add(payload.len() as u64);
    }
    (events, bytes)
}

type SubmissionResult = Result<(), StoreError>;

struct BatchCompletion {
    results: Vec<Result<WriteResult, StoreError>>,
    halt: Option<String>,
}

enum BatchOutcome {
    Complete(BatchCompletion),
    IdentityHalted(String),
    MixedCommitFailed(StoreError),
    Retry(String),
}

// The outer option indicates admission. The receiver is present only for an
// idle writer, where a caller of the disk-fold path can wait for its checkpoint.
#[cfg(test)]
fn enqueue_snapshot(
    inner: &Inner,
    session: SessionId,
    seq: u64,
    reducers_epoch: u64,
    payload: Vec<u8>,
) -> Option<Option<oneshot::Receiver<Result<WriteResult, StoreError>>>> {
    let budget = &inner.bulk_budget;
    let bytes = payload.len();
    let charge = bytes.clamp(1, budget.max_bytes as usize) as u32;
    let op_budget = Arc::clone(&budget.ops).try_acquire_owned().ok()?;
    let byte_budget = Arc::clone(&budget.bytes)
        .try_acquire_many_owned(charge)
        .ok()?;
    let mut st = inner.state();
    if st.raw_tx_active || st.raw_tx_waiters != 0 || st.degraded.is_some() {
        return None;
    }
    let (waiter, receiver) = if st.is_empty() {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    st.bulk.push_back(QueueEntry {
        op: Arc::new(QueuedOp {
            durable: Some(DurableWrite::Snapshot {
                session,
                seq,
                reducers_epoch,
                payload,
            }),
            events: Vec::new(),
            blobs: Vec::new(),
        }),
        waiter,
        cache_applied: false,
        submitted_at: Instant::now(),
        bytes,
        _op_budget: op_budget,
        byte_budget,
    });
    inner.wake.notify_one();
    Some(receiver)
}

fn submit_pending_snapshot(inner: &Inner) {
    let budget = &inner.bulk_budget;
    loop {
        {
            let st = inner.state();
            if st.pending_snapshots.is_empty() && st.snapshot_ready.is_none() {
                return;
            }
        }
        let Ok(op_budget) = Arc::clone(&budget.ops).try_acquire_owned() else {
            return;
        };
        let (session, request, retry) = {
            let mut st = inner.state();
            if st.raw_tx_active || st.raw_tx_waiters != 0 || st.degraded.is_some() {
                return;
            }
            if let Some(op) = st.snapshot_ready.take() {
                let Some((session, _, _)) = st.snapshot_in_flight else {
                    unreachable!("retry owns the snapshot slot");
                };
                (session, None, Some(op))
            } else {
                if st.snapshot_in_flight.is_some() {
                    return;
                }
                let Some(&session) = st.pending_snapshots.keys().next() else {
                    return;
                };
                st.snapshot_in_flight = Some((session, 0, 0));
                (
                    session,
                    st.pending_snapshots.remove(&session).flatten(),
                    None,
                )
            }
        };
        let (op, waiter) = if let Some(ready) = retry {
            ready
        } else {
            let waiter = request.and_then(|request| request.waiter);
            let (reducers, generation) = inner.projections.reducer_generation();
            let Some((base, epoch)) = inner
                .projections
                .periodic_snapshot(session)
                .filter(|(_, epoch)| *epoch == generation)
            else {
                inner.state().snapshot_in_flight = None;
                inner.queue_progress.notify_waiters();
                if let Some(waiter) = waiter {
                    let _ = waiter.send(Ok(WriteResult::default()));
                }
                continue;
            };
            let seq = base.projection.last_seq;
            let superseded = {
                let mut st = inner.state();
                if st.snapshot_in_flight != Some((session, 0, 0)) {
                    continue;
                }
                st.snapshot_in_flight = Some((session, seq, epoch));
                if st.pending_snapshots.get(&session).is_some_and(|request| {
                    request
                        .as_ref()
                        .is_none_or(|request| request.reducers_epoch == epoch && request.seq <= seq)
                }) {
                    st.pending_snapshots.remove(&session).flatten()
                } else {
                    None
                }
            };
            if let Some(waiter) = superseded.and_then(|request| request.waiter) {
                let _ = waiter.send(Ok(WriteResult::default()));
            }
            #[cfg(test)]
            inner.snapshot_encodes.fetch_add(1, Ordering::Relaxed);
            let mut buffer = SnapshotBuffer {
                bytes: Vec::new(),
                limit: budget.max_bytes as usize,
            };
            if let Err(error) = inner.projections.render(session, &base).and_then(|view| {
                view.write_snapshot_with(&mut buffer, &inner.projections.signature(&reducers))
                    .map_err(StoreError::from)
            }) {
                let oversized = matches!(&error, StoreError::Json(error) if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge));
                if oversized {
                    inner
                        .projections
                        .mark_oversized_snapshot(session, seq, epoch);
                } else {
                    tracing::debug!(%session, %error, "periodic snapshot not encoded");
                }
                inner.state().snapshot_in_flight = None;
                inner.queue_progress.notify_waiters();
                if let Some(waiter) = waiter {
                    let _ = waiter.send(if oversized {
                        Ok(WriteResult::default())
                    } else {
                        Err(error)
                    });
                }
                continue;
            }
            let payload = buffer.bytes;
            (
                Arc::new(QueuedOp {
                    durable: Some(DurableWrite::Snapshot {
                        session,
                        seq,
                        reducers_epoch: epoch,
                        payload,
                    }),
                    events: Vec::new(),
                    blobs: Vec::new(),
                }),
                waiter,
            )
        };
        let Some(DurableWrite::Snapshot {
            session,
            seq,
            reducers_epoch,
            payload,
        }) = &op.durable
        else {
            unreachable!("snapshot slot contains a snapshot");
        };
        let bytes = payload.len();
        let charge = bytes.clamp(1, budget.max_bytes as usize) as u32;
        let mut st = inner.state();
        if st.snapshot_in_flight != Some((*session, *seq, *reducers_epoch)) {
            continue;
        }
        let Ok(byte_budget) = Arc::clone(&budget.bytes).try_acquire_many_owned(charge) else {
            // Keep one encoded checkpoint while ordinary writes free capacity.
            st.snapshot_ready = Some((op, waiter));
            return;
        };
        st.bulk.push_back(QueueEntry {
            op,
            waiter,
            cache_applied: false,
            submitted_at: Instant::now(),
            bytes,
            _op_budget: op_budget,
            byte_budget,
        });
        return;
    }
}

fn finish_snapshot(st: &mut QueueState, op: &Arc<QueuedOp>, retry: bool) {
    let Some(DurableWrite::Snapshot {
        session,
        seq,
        reducers_epoch,
        ..
    }) = &op.durable
    else {
        return;
    };
    if st.snapshot_in_flight != Some((*session, *seq, *reducers_epoch)) {
        return;
    }
    if retry {
        st.snapshot_ready = Some((Arc::clone(op), None));
    } else {
        st.snapshot_in_flight = None;
    }
}

async fn run_writer_task(inner: &Inner) {
    let mut backoff = RETRY_BASE;
    let mut ops = Vec::with_capacity(MAX_GROUP_OPS);
    let mut high_water = 0;
    let mut dynamic = false;
    loop {
        if ops.is_empty() {
            let notified = inner.wake.notified();
            submit_pending_snapshot(inner);
            {
                let mut st = inner.state();
                if st.flush_halted.is_none() && !st.raw_tx_active && !st.publishing {
                    let numbered = st.queue.len();
                    while st.queue.len() < MAX_GROUP_OPS
                        && !(st.raw_tx_waiters != 0 && st.raw_has_priority())
                    {
                        let Some(entry) = st.take_next() else { break };
                        st.queue.push_back(entry);
                    }

                    high_water = st.next_seq;
                    // A WAL-limited split leaves a dynamic group's suffix
                    // unnumbered at the head. It is numbered like new entries.
                    let numbered = if st.dynamic_active { 0 } else { numbered };
                    dynamic = st
                        .queue
                        .iter()
                        .skip(numbered)
                        .any(|entry| entry.op.durable.is_some() && !entry.op.events.is_empty());
                    st.dynamic_active = dynamic;
                    if !dynamic {
                        let mut next_seq = st.next_seq;
                        for entry in st.queue.iter_mut().skip(numbered) {
                            number_entry(&mut next_seq, entry);
                        }
                        st.next_seq = next_seq;
                    }
                    ops.extend(
                        st.queue
                            .iter()
                            .take(MAX_GROUP_OPS)
                            .map(|entry| Arc::clone(&entry.op)),
                    );
                }
            }
            if ops.is_empty() {
                notified.await;
                continue;
            }
        }

        let durable_ops = ops.iter().filter(|op| op.durable.is_some()).count();
        let mixed = durable_ops != 0;
        let tx_t = hya_native_v3_wire::domain::bench::phase::start();
        let executed = {
            let execute = async {
                match verify_file_identity(&inner.db_path, inner.db_identity) {
                    Ok(()) if mixed => {
                        execute_mixed_with_wal_limit(inner, &ops, dynamic.then_some(high_water))
                            .await
                    }
                    Ok(()) => execute_with_wal_limit(inner, &ops)
                        .await
                        .map(BatchOutcome::Complete),
                    Err(IdentityFault::Halted(reason)) => Ok(BatchOutcome::IdentityHalted(reason)),
                    Err(IdentityFault::Transient(reason)) => Ok(BatchOutcome::Retry(reason)),
                }
            };
            tokio::pin!(execute);
            tokio::select! {
                biased;
                result = &mut execute => result,
                _ = tokio::time::sleep(inner.write_timeout) => {
                    let reason = format!("write exceeded {:?} synchronous commit limit", inner.write_timeout);
                    degrade_locked(inner, &mut inner.state(), &reason);
                    acknowledge_degraded(inner);
                    // A late commit can still succeed. Keep polling the same transaction.
                    execute.await
                }
            }
        };
        hya_native_v3_wire::domain::bench::phase::end(
            hya_native_v3_wire::domain::bench::phase::SQLITE_TX,
            tx_t,
        );

        {
            let mut st = inner.state();
            st.metrics.writer_groups += 1;
            st.metrics.durable_ops += durable_ops as u64;
        }
        let reason = match executed {
            Ok(BatchOutcome::Complete(completion)) => {
                publish_batch(inner, &mut ops, completion);
                if !inner.wal.needs_truncate() {
                    inner
                        .projections
                        .kick_spill(&inner.writer_pool, inner.write_timeout);
                }
                backoff = RETRY_BASE;
                continue;
            }
            Ok(BatchOutcome::IdentityHalted(reason)) => {
                let mut st = inner.state();
                if mixed {
                    retain_ordinary_for_retry(
                        &mut st,
                        &mut ops,
                        StoreError::StoreDegraded {
                            reason: reason.clone(),
                        },
                    );
                }
                halt_identity_locked(inner, &mut st, &reason);
                drop(st);
                acknowledge_degraded(inner);
                ops.clear();
                continue;
            }
            Ok(BatchOutcome::MixedCommitFailed(error)) if dynamic => {
                // The outcome of COMMIT is ambiguous. A guarded op may have
                // consumed sequences and changed claim state on disk.
                halt_ambiguous_mixed_batch(inner, &mut ops, error);
                continue;
            }
            Ok(BatchOutcome::MixedCommitFailed(error)) => {
                let reason = error.to_string();
                retain_ordinary_for_retry(&mut inner.state(), &mut ops, error);
                reason
            }
            Ok(BatchOutcome::Retry(reason)) => {
                if mixed {
                    retain_ordinary_for_retry(
                        &mut inner.state(),
                        &mut ops,
                        StoreError::StoreDegraded {
                            reason: reason.clone(),
                        },
                    );
                }
                reason
            }
            Err(error) if mixed => {
                let reason = error.to_string();
                if is_event_log_pk_conflict(&error) {
                    halt_ambiguous_mixed_batch(inner, &mut ops, error);
                    continue;
                }
                retain_ordinary_for_retry(&mut inner.state(), &mut ops, error);
                reason
            }
            Err(error) if error.is_storage_fault() => error.to_string(),
            Err(error) => {
                // A failure of the transaction itself has no isolated submission
                // to reject. Preserve the outstanding prefix for reporting.
                halt_flusher_locked(inner, &mut inner.state(), &error.to_string());
                acknowledge_degraded(inner);
                ops.clear();
                continue;
            }
        };
        // Entries never leave the numbered prefix during an attempt. Keep the
        // same group ahead of both lanes throughout backoff and recovery.
        degrade_locked(inner, &mut inner.state(), &reason);
        acknowledge_degraded(inner);
        tokio::time::sleep(backoff).await;
        let mut st = inner.state();
        if st.flush_halted.is_some() {
            ops.clear();
        } else if st.is_empty() {
            st.acknowledge_in_ram = false;
            st.degraded = None;
        }
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

fn retain_ordinary_for_retry(st: &mut QueueState, ops: &mut Vec<Arc<QueuedOp>>, error: StoreError) {
    let count = ops.len();
    ops.clear();
    let mut retained = VecDeque::new();
    for _ in 0..count {
        let Some(mut entry) = st.queue.pop_front() else {
            unreachable!("active group owns the numbered prefix");
        };
        if entry.op.durable.is_some() {
            finish_snapshot(st, &entry.op, error.is_storage_fault());
            if let Some(tx) = entry.waiter.take() {
                let _ = tx.send(Err(error.clone()));
            }
        } else {
            if st.dynamic_active {
                number_entry(&mut st.next_seq, &mut entry);
            }
            retained.push_back(entry);
        }
    }
    retained.append(&mut st.queue);
    st.queue = retained;
    st.dynamic_active = false;
}

fn halt_ambiguous_mixed_batch(inner: &Inner, ops: &mut Vec<Arc<QueuedOp>>, error: StoreError) {
    let mut st = inner.state();
    let reason = error.to_string();
    // Leave already acknowledged ordinary entries available for replay and
    // reject unacknowledged entries without assigning speculative sequences.
    st.publishing = true;
    halt_flusher_locked(inner, &mut st, &reason);
    st.queue.retain_mut(|entry| {
        if let Some(tx) = entry.waiter.take() {
            let _ = tx.send(Err(error.clone()));
        }
        entry.cache_applied
    });
    while let Some(entry) = st.take_next() {
        if let Some(tx) = entry.waiter {
            let _ = tx.send(Err(StoreError::StoreDegraded {
                reason: reason.clone(),
            }));
        }
    }
    st.publishing = false;
    st.dynamic_active = false;
    ops.clear();
}

fn publish_batch(inner: &Inner, ops: &mut Vec<Arc<QueuedOp>>, mut completion: BatchCompletion) {
    let split = completion.results.len() < ops.len();
    let publication = inner
        .cache_publish
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    {
        let mut st = inner.state();
        st.publishing = true;
        let mut has_events = false;
        for (op, result) in ops.iter().zip(&completion.results) {
            if let Ok(result) = result {
                st.acknowledge_in_ram = false;
                for (_, env) in committed_envelopes(op, result) {
                    has_events = true;
                    st.next_seq = st.next_seq.max(env.seq.0);
                }
            }
        }
        if has_events {
            inner.fence_projections();
            st.publishing_events = true;
        }
    }
    let apply_t = hya_native_v3_wire::domain::bench::phase::start();
    let due = inner.projections.apply_envelopes(
        ops.iter()
            .zip(&completion.results)
            .filter_map(|(op, result)| {
                result
                    .as_ref()
                    .ok()
                    .map(|result| committed_envelopes(op, result))
            })
            .flatten(),
        true,
    );
    for (op, result) in ops.iter().zip(&completion.results) {
        if let Ok(result) = result
            && result.snapshot_written
            && let Some(DurableWrite::Snapshot {
                session,
                seq,
                reducers_epoch,
                ..
            }) = &op.durable
        {
            inner
                .projections
                .mark_persisted(*session, *seq, *reducers_epoch);
        }
    }
    hya_native_v3_wire::domain::bench::phase::end(
        hya_native_v3_wire::domain::bench::phase::CACHE_APPLY,
        apply_t,
    );
    // Return ownership to the queue before moving envelopes to the waiters.
    ops.clear();

    let mut st = inner.state();
    st.schedule_snapshots(due, inner.bulk_budget.max_ops);
    let mut retained = Vec::new();
    let mut removed_acknowledged = false;
    for result in completion.results {
        let Some(mut entry) = st.queue.pop_front() else {
            unreachable!("only the writer removes the active group");
        };
        finish_snapshot(
            &mut st,
            &entry.op,
            result.as_ref().is_err_and(StoreError::is_storage_fault),
        );
        match result {
            Ok(result) => {
                if !entry.cache_applied {
                    for (_, envelope) in committed_envelopes(&entry.op, &result) {
                        inner.placements.event(envelope);
                    }
                }
                removed_acknowledged |= entry.cache_applied;
                entry.acknowledge(true, result);
            }
            Err(error) if entry.cache_applied => {
                completion.halt.get_or_insert_with(|| error.to_string());
                retained.push(entry);
            }
            Err(error) => {
                if let Some(tx) = entry.waiter.take() {
                    let _ = tx.send(Err(error));
                }
            }
        }
    }
    for entry in retained.into_iter().rev() {
        st.queue.push_front(entry);
    }
    if removed_acknowledged {
        st.refresh_acknowledged_tail();
    }
    st.publishing = false;
    if st.publishing_events {
        st.publishing_events = false;
        inner.fence_projections();
    }
    st.dynamic_active &= split;
    if let Some(reason) = completion.halt.or_else(|| st.flush_halted.clone()) {
        halt_flusher_locked(inner, &mut st, &reason);
    } else if st.is_empty() && st.flush_halted.is_none() {
        st.acknowledge_in_ram = false;
        st.degraded = None;
    } else if !st.acknowledge_in_ram && st.queue.is_empty() {
        st.degraded = None;
    }
    if st.is_empty() {
        st.interactive_streak = 0;
    }
    let acknowledge_in_ram = st.acknowledge_in_ram;
    drop(publication);
    drop(st);
    if acknowledge_in_ram {
        acknowledge_degraded(inner);
    }
    inner.queue_progress.notify_waiters();
}

fn committed_envelopes<'a>(
    op: &'a QueuedOp,
    result: &'a WriteResult,
) -> impl Iterator<Item = (SessionId, &'a Envelope)> {
    op.events
        .iter()
        .enumerate()
        .map(|(i, (session, env, _))| (*session, result.envelopes.get(i).unwrap_or(env)))
}

fn is_event_log_pk_conflict(error: &StoreError) -> bool {
    let StoreError::Sqlite(sqlx_err) = error else {
        return false;
    };
    let sqlx::Error::Database(db) = sqlx_err.as_ref() else {
        return false;
    };
    db.message().contains("event_log.seq")
        && db
            .code()
            .and_then(|c| c.parse::<u32>().ok())
            .is_some_and(|c| c & 0xff == 19)
}

enum Landing {
    Absent,
    Matching,
    Conflict(u64),
}

async fn verify_events_already_landed(
    tx: &mut Transaction<'_, Sqlite>,
    op: &QueuedOp,
) -> Result<Landing, StoreError> {
    let mut first_match = None;
    let mut missing = false;
    for (session, envelope, payload) in &op.events {
        let seq = i64::try_from(envelope.seq.0).map_err(|_| {
            StoreError::from(sqlx::Error::Protocol("sequence exceeds i64 range".into()))
        })?;
        let row: Option<(Vec<u8>, String, i64)> =
            sqlx::query_as("SELECT session_id, payload, ts FROM event_log WHERE seq = ?")
                .bind(seq)
                .fetch_optional(&mut **tx)
                .await?;
        match row {
            Some((disk_session, disk_payload, disk_ts))
                if disk_session == session.storage_key()
                    && disk_payload == *payload
                    && disk_ts == envelope.ts_millis =>
            {
                first_match.get_or_insert(envelope.seq.0);
            }
            Some(_) => return Ok(Landing::Conflict(envelope.seq.0)),
            None => missing = true,
        }
    }
    Ok(match first_match {
        Some(seq) if missing => Landing::Conflict(seq),
        Some(_) => Landing::Matching,
        // Blob-only submissions are replayable via INSERT OR IGNORE.
        None => Landing::Absent,
    })
}

enum BatchAttempt {
    Written(Vec<SubmissionResult>),
    Rejected(StoreError),
    Isolate,
    Aborted { index: usize, error: StoreError },
    Verify,
    Conflict { prefix: usize, seq: u64 },
}

async fn execute_with_wal_limit(
    inner: &Inner,
    ops: &[Arc<QueuedOp>],
) -> Result<BatchCompletion, StoreError> {
    let mut count = ops.len();
    let mut force = false;
    loop {
        match execute_batch_on_disk(inner, &ops[..count], force).await {
            // A single submission that can't fit in an empty WAL is rejected
            // atomically. Smaller prefixes preserve the order of the queue.
            Err(error) if wal::hit_ceiling(&error) => {
                if force {
                    if count == 1 {
                        return Ok(BatchCompletion {
                            results: vec![Err(StoreError::WalPayloadTooLarge {
                                ceiling: inner.wal.ceiling(),
                            })],
                            halt: None,
                        });
                    }
                    count /= 2;
                }
                force = true;
            }
            result => return result,
        }
    }
}

async fn execute_mixed_with_wal_limit(
    inner: &Inner,
    ops: &[Arc<QueuedOp>],
    high_water: Option<u64>,
) -> Result<BatchOutcome, StoreError> {
    let mut count = ops.len();
    let mut force = false;
    loop {
        match execute_mixed_batch(inner, &ops[..count], high_water, force).await {
            Err(error) if wal::hit_ceiling(&error) => {
                if force {
                    if count == 1 {
                        return Ok(BatchOutcome::Complete(BatchCompletion {
                            results: vec![Err(StoreError::WalPayloadTooLarge {
                                ceiling: inner.wal.ceiling(),
                            })],
                            halt: None,
                        }));
                    }
                    count /= 2;
                }
                force = true;
            }
            result => return result,
        }
    }
}

async fn execute_mixed_batch(
    inner: &Inner,
    ops: &[Arc<QueuedOp>],
    high_water: Option<u64>,
    force: bool,
) -> Result<BatchOutcome, StoreError> {
    let mut snapshots = HashMap::new();
    for (index, op) in ops.iter().enumerate() {
        if let Some(DurableWrite::Snapshot { session, seq, .. }) = &op.durable {
            let latest = snapshots.entry(*session).or_insert((*seq, index));
            *latest = (*latest).max((*seq, index));
        }
    }

    let mut aborted = HashMap::new();
    'retry: loop {
        let mut conn = inner.writer_pool.acquire().await?;
        inner.wal.prepare_write(force).await?;
        #[cfg(test)]
        let writer_start = Instant::now();
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        let acquired = Instant::now();
        let mut work = WriteQueueMetrics::default();

        let mut results = Vec::with_capacity(ops.len());
        let mut next_seq = high_water.unwrap_or_default();
        let mut failures = FailedSessions::default();
        for (index, op) in ops.iter().enumerate() {
            let kind = op.durable.as_ref();
            if let Some(error) = aborted
                .get(&index)
                .cloned()
                .or_else(|| failures.dependency_error(op))
            {
                if kind.is_none() {
                    failures.record(op);
                }
                results.push(Err(error));
                continue;
            }
            if let Some(DurableWrite::Snapshot { session, .. }) = kind
                && snapshots[session].1 != index
            {
                results.push(Ok(WriteResult::default()));
                continue;
            }
            let started = Instant::now();
            sqlx::query("SAVEPOINT append_op").execute(&mut *tx).await?;
            let mut event_time = Duration::ZERO;
            let mut blob_time = Duration::ZERO;
            let result = match kind {
                Some(kind) => {
                    write_durable_submission(
                        &mut tx,
                        op,
                        kind,
                        next_seq,
                        &mut event_time,
                        &mut blob_time,
                    )
                    .await
                }
                None if high_water.is_some() => {
                    async {
                        insert_blobs(&mut tx, &op.blobs).await?;
                        let envelopes = write_numbered_events(&mut tx, op, next_seq).await?;
                        Ok(WriteResult {
                            envelopes,
                            ..WriteResult::default()
                        })
                    }
                    .await
                }
                None => write_submission(&mut tx, op, false)
                    .await
                    .map(|()| WriteResult::default()),
            };
            match &result {
                Ok(result) => {
                    sqlx::query("RELEASE SAVEPOINT append_op")
                        .execute(&mut *tx)
                        .await?;
                    if let Some(env) = result.envelopes.last() {
                        next_seq = env.seq.0;
                    }
                }
                Err(error)
                    if error.is_storage_fault()
                        || is_event_log_pk_conflict(error)
                        || wal::hit_ceiling(error) =>
                {
                    return Err(error.clone());
                }
                Err(error) => {
                    if let Err(rollback) = sqlx::query("ROLLBACK TO SAVEPOINT append_op")
                        .execute(&mut *tx)
                        .await
                    {
                        if sqlite_autocommit(&mut tx).await? {
                            aborted.insert(index, error.clone());
                            drop(tx);
                            conn.close_on_drop();
                            continue 'retry;
                        }
                        return Err(rollback.into());
                    }
                    sqlx::query("RELEASE SAVEPOINT append_op")
                        .execute(&mut *tx)
                        .await?;
                }
            }
            let elapsed = started.elapsed();
            if kind.is_some() {
                work.auxiliary_time += elapsed - event_time;
            }
            match kind {
                Some(DurableWrite::Guarded(guards)) => {
                    work.guarded_time += elapsed;
                    work.guarded_blob_time += blob_time;
                    let guard_time = elapsed - event_time - blob_time;
                    if guards.fence_only() {
                        work.fence_time += guard_time;
                    } else {
                        work.batch_guard_time += guard_time;
                    }
                }
                Some(DurableWrite::Mutation(MutationKind::BundleClaim, _)) => {
                    work.bundle_claim_time += elapsed
                }
                Some(DurableWrite::Mutation(MutationKind::BundleState, _)) => {
                    work.bundle_state_time += elapsed
                }
                Some(DurableWrite::Mutation(MutationKind::Other, _)) => {}
                Some(DurableWrite::Snapshot { .. }) => {
                    work.snapshot_time += elapsed;
                    work.snapshot_upserts += 1;
                }
                None if result.is_err() => failures.record(op),
                None => {}
            }
            results.push(result);
        }

        for (index, op) in ops.iter().enumerate() {
            if let Some(DurableWrite::Snapshot { session, .. }) = &op.durable
                && snapshots[session].1 != index
                && let Err(error) = &results[snapshots[session].1]
            {
                results[index] = Err(error.clone());
            }
        }
        #[cfg(test)]
        let commit_start = Instant::now();
        if let Err(error) = tx.commit().await {
            conn.close_on_drop();
            let error: StoreError = error.into();
            if wal::hit_ceiling(&error) {
                return Err(error);
            }
            return Ok(BatchOutcome::MixedCommitFailed(error));
        }
        #[cfg(test)]
        read_in_code_tests::record_commit(writer_start, commit_start);
        let mut st = inner.state();
        st.metrics.writer_time += acquired.elapsed();
        st.metrics.auxiliary_time += work.auxiliary_time;
        st.metrics.guarded_time += work.guarded_time;
        st.metrics.fence_time += work.fence_time;
        st.metrics.batch_guard_time += work.batch_guard_time;
        st.metrics.guarded_blob_time += work.guarded_blob_time;
        st.metrics.bundle_state_time += work.bundle_state_time;
        st.metrics.bundle_claim_time += work.bundle_claim_time;
        st.metrics.snapshot_time += work.snapshot_time;
        st.metrics.snapshot_upserts += work.snapshot_upserts;
        return Ok(BatchOutcome::Complete(BatchCompletion {
            results,
            halt: None,
        }));
    }
}

async fn write_durable_submission(
    tx: &mut Transaction<'_, Sqlite>,
    op: &QueuedOp,
    kind: &DurableWrite,
    seq: u64,
    event_time: &mut Duration,
    blob_time: &mut Duration,
) -> Result<WriteResult, StoreError> {
    match kind {
        DurableWrite::Guarded(guards) => {
            let now = now_millis();
            let acquired = guards.check_and_acquire(tx, now).await?;
            if !op.blobs.is_empty() {
                let started = Instant::now();
                let result = insert_blobs(tx, &op.blobs).await;
                *blob_time = started.elapsed();
                result?;
            }
            let started = Instant::now();
            let envelopes = write_numbered_events(tx, op, seq).await;
            *event_time = started.elapsed();
            let envelopes = envelopes?;
            guards.release(tx, now).await?;
            Ok(WriteResult {
                envelopes,
                value: Some(Box::new(acquired)),
                ..WriteResult::default()
            })
        }
        DurableWrite::Mutation(_, mutation) => {
            let value = mutation.execute(tx).await?;
            Ok(WriteResult {
                value: Some(value),
                ..WriteResult::default()
            })
        }
        DurableWrite::Snapshot {
            session,
            seq,
            payload,
            ..
        } => {
            let snapshot_written =
                crate::projection_cache::persist_snapshot(tx, *session, *seq, payload).await?;
            Ok(WriteResult {
                snapshot_written,
                ..WriteResult::default()
            })
        }
    }
}

async fn write_numbered_events(
    tx: &mut Transaction<'_, Sqlite>,
    op: &QueuedOp,
    mut seq: u64,
) -> Result<Vec<Envelope>, StoreError> {
    let mut envelopes = Vec::with_capacity(op.events.len());
    for (session, env, payload) in &op.events {
        seq += 1;
        let (seq, ts_millis) =
            crate::insert_event_in_tx(tx, *session, &env.event, Some((seq, now_millis(), payload)))
                .await?;
        envelopes.push(Envelope {
            seq,
            ts_millis,
            event: env.event.clone(),
        });
    }
    Ok(envelopes)
}

async fn execute_batch_on_disk(
    inner: &Inner,
    ops: &[Arc<QueuedOp>],
    force: bool,
) -> Result<BatchCompletion, StoreError> {
    let pool = &inner.writer_pool;
    let wal = &inner.wal;
    let mut conn = pool.acquire().await?;
    wal.prepare_write(force).await?;
    let mut verify = false;
    let mut optimistic = ops.len() > 1;
    let mut aborted = HashMap::new();
    loop {
        #[cfg(test)]
        let writer_start = Instant::now();
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        let acquired = Instant::now();

        let attempt = if optimistic {
            match write_optimistic_batch(&mut tx, ops).await {
                Ok(()) => Ok(BatchAttempt::Written(
                    (0..ops.len()).map(|_| Ok(())).collect(),
                )),
                Err(error) if is_event_log_pk_conflict(&error) => Ok(BatchAttempt::Verify),
                Err(error) if error.is_storage_fault() => Err(error),
                Err(_) => Ok(BatchAttempt::Isolate),
            }
        } else {
            write_batch(&mut tx, ops, verify, &aborted).await
        };
        if let Ok(BatchAttempt::Written(results)) = attempt {
            #[cfg(test)]
            let commit_start = Instant::now();
            if let Err(error) = tx.commit().await {
                conn.close_on_drop();
                return Err(error.into());
            }
            #[cfg(test)]
            read_in_code_tests::record_commit(writer_start, commit_start);
            inner.state().metrics.writer_time += acquired.elapsed();
            return Ok(BatchCompletion {
                results: results
                    .into_iter()
                    .map(|result| result.map(|()| WriteResult::default()))
                    .collect(),
                halt: None,
            });
        }
        let mut rollback = tx.rollback().await;
        let retire = rollback.is_err();
        if retire {
            // SQLite may have ended the transaction before SQLx could roll it
            // back. Its transaction depth is then stale.
            conn.close_on_drop();
            if attempt.is_ok() && sqlite_autocommit(&mut conn).await? {
                rollback = Ok(());
            }
        }
        match attempt? {
            BatchAttempt::Rejected(error) => {
                rollback?;
                return Ok(BatchCompletion {
                    results: vec![Err(error)],
                    halt: None,
                });
            }
            BatchAttempt::Isolate => {
                rollback?;
                optimistic = false;
            }
            BatchAttempt::Aborted { index, error } => {
                rollback?;
                aborted.insert(index, error);
            }
            BatchAttempt::Verify => {
                rollback?;
                optimistic = false;
                verify = true;
            }
            BatchAttempt::Conflict { prefix, seq } => {
                return Ok(BatchCompletion {
                    results: (0..prefix).map(|_| Ok(WriteResult::default())).collect(),
                    halt: Some(format!("foreign writer conflict on event_log.seq {seq}")),
                });
            }
            BatchAttempt::Written(_) => unreachable!(),
        }
        if retire {
            drop(conn);
            conn = pool.acquire().await?;
        }
    }
}

async fn sqlite_autocommit(conn: &mut sqlx::SqliteConnection) -> Result<bool, StoreError> {
    let mut handle = conn.lock_handle().await?;
    // The locked handle grants exclusive access to the live connection.
    Ok(unsafe { libsqlite3_sys::sqlite3_get_autocommit(handle.as_raw_handle().as_ptr()) != 0 })
}

#[derive(Default)]
struct FailedSessions {
    sessions: HashSet<SessionId>,
    created: HashSet<SessionId>,
}

impl FailedSessions {
    fn dependency_error(&self, op: &QueuedOp) -> Option<StoreError> {
        op.blobs
            .iter()
            .map(|(session, _, _)| session)
            .chain(op.events.iter().map(|(session, _, _)| session))
            .find(|session| self.sessions.contains(*session))
            .or_else(|| {
                op.events.iter().find_map(|(_, env, _)| match &env.event {
                    Event::SessionCreated {
                        parent: Some(parent),
                        ..
                    } if self.created.contains(parent) => Some(parent),
                    _ => None,
                })
            })
            .map(|session| {
                StoreError::InvalidEvent(format!(
                    "an earlier submission in the same writer group failed for session {session}"
                ))
            })
    }

    fn record(&mut self, op: &QueuedOp) {
        self.sessions
            .extend(op.blobs.iter().map(|(session, _, _)| *session));
        for (session, env, _) in &op.events {
            self.sessions.insert(*session);
            if let Event::SessionCreated { session, .. } = env.event {
                self.created.insert(session);
                self.sessions.insert(session);
            }
        }
    }
}

async fn write_batch(
    tx: &mut Transaction<'_, Sqlite>,
    ops: &[Arc<QueuedOp>],
    verify: bool,
    aborted: &HashMap<usize, StoreError>,
) -> Result<BatchAttempt, StoreError> {
    let mut results = Vec::with_capacity(ops.len());
    let mut failures = FailedSessions::default();
    let mut landed_prefix = 0;
    // The outer transaction already isolates a singleton submission.
    let savepoint = ops.len() > 1;
    while results.len() < ops.len() {
        let i = results.len();
        let op = &ops[i];
        if verify {
            match verify_events_already_landed(tx, op).await? {
                Landing::Matching => {
                    if landed_prefix == i {
                        landed_prefix += 1;
                    }
                    results.push(Ok(()));
                    continue;
                }
                Landing::Conflict(seq) => {
                    return Ok(BatchAttempt::Conflict {
                        prefix: landed_prefix,
                        seq,
                    });
                }
                Landing::Absent => {}
            }
        }

        let result = if let Some(error) = aborted.get(&i) {
            Err(error.clone())
        } else if let Some(error) = failures.dependency_error(op) {
            Err(error)
        } else {
            match write_submission(tx, op, savepoint).await {
                Err(error) if !verify && is_event_log_pk_conflict(&error) => {
                    return Ok(BatchAttempt::Verify);
                }
                Err(error) if error.is_storage_fault() => return Err(error),
                Err(error) if !savepoint => return Ok(BatchAttempt::Rejected(error)),
                Err(error) => {
                    if let Err(rollback) = sqlx::query("ROLLBACK TO SAVEPOINT append_op")
                        .execute(&mut **tx)
                        .await
                    {
                        if sqlite_autocommit(tx).await? {
                            // Replay the entire group in a fresh transaction,
                            // rejecting the submission that ended this one.
                            return Ok(BatchAttempt::Aborted { index: i, error });
                        }
                        return Err(rollback.into());
                    }
                    sqlx::query("RELEASE SAVEPOINT append_op")
                        .execute(&mut **tx)
                        .await?;
                    Err(error)
                }
                Ok(()) => Ok(()),
            }
        };
        if result.is_err() {
            failures.record(op);
        }
        results.push(result);
    }
    Ok(BatchAttempt::Written(results))
}

fn append_only_event(op: &QueuedOp) -> Option<&(SessionId, Envelope, String)> {
    if op.blobs.is_empty()
        && let [event] = op.events.as_slice()
        && !crate::materialize::updates_side_tables(&event.1.event)
    {
        Some(event)
    } else {
        None
    }
}

// A failed optimistic attempt is rolled back in full. The isolated pass
// then runs each submission in order to identify failures and their dependents.
async fn write_optimistic_batch(
    tx: &mut Transaction<'_, Sqlite>,
    mut ops: &[Arc<QueuedOp>],
) -> SubmissionResult {
    while let Some((first, rest)) = ops.split_first() {
        let ready = ops
            .iter()
            .take_while(|op| append_only_event(op).is_some())
            .count();
        if ready == 0 {
            write_submission(tx, first, false).await?;
            ops = rest;
            continue;
        }
        let (mut run, rest) = ops.split_at(ready);
        ops = rest;
        while !run.is_empty() {
            let power = run.len().ilog2();
            let (chunk, rest) = run.split_at(1 << power);
            run = rest;
            let rows = chunk.len();
            let mut query = sqlx::query(&APPEND_SQL[power as usize]);
            for op in chunk {
                let Some((session, env, payload)) = append_only_event(op) else {
                    unreachable!("only append-only submissions were selected");
                };
                query = crate::bind_event_insert(
                    query,
                    *session,
                    Some(env.seq.0),
                    env.ts_millis,
                    payload,
                )?;
            }
            if query.execute(&mut **tx).await?.rows_affected() != rows as u64 {
                return Err(sqlx::Error::RowNotFound.into());
            }
        }
    }
    Ok(())
}

async fn write_submission(
    tx: &mut Transaction<'_, Sqlite>,
    op: &QueuedOp,
    savepoint: bool,
) -> SubmissionResult {
    if savepoint {
        sqlx::query("SAVEPOINT append_op")
            .execute(&mut **tx)
            .await?;
    }
    insert_blobs(tx, &op.blobs).await?;
    for (session, envelope, payload) in &op.events {
        crate::insert_event_in_tx(
            tx,
            *session,
            &envelope.event,
            Some((envelope.seq.0, envelope.ts_millis, payload)),
        )
        .await?;
    }
    if savepoint {
        sqlx::query("RELEASE SAVEPOINT append_op")
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn read_disk_high_water(pool: &SqlitePool) -> Result<u64, StoreError> {
    let mut conn = pool.acquire().await?;
    let max_event: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM event_log")
        .fetch_one(&mut *conn)
        .await?;
    let max_auto: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'event_log'), 0)",
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(max_event.max(max_auto).max(0) as u64)
}

pub(crate) async fn run_with_timeout<F, T>(
    operation: &'static str,
    timeout: Duration,
    fut: F,
) -> Result<T, StoreError>
where
    F: Future<Output = Result<T, StoreError>>,
{
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| StoreError::StorageTimeout { operation, timeout })?
}

#[cfg(test)]
#[path = "read_in_code_tests.rs"]
mod read_in_code_tests;

#[cfg(test)]
#[path = "write_queue_tests.rs"]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
