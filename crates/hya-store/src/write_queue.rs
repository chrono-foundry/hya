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
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hya_proto::{Envelope, Event, EventSeq, Projection, SessionId, now_millis};
use sqlx::{Connection as _, Row as _, Sqlite, SqlitePool, Transaction};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};

use crate::StoreError;
use crate::projection_cache::{Folded, PreparedFold, ProjectionCache};
use crate::wal::{self, WalCheckpointer};

/// Maximum wait for opening and migrating a file-backed store before falling back to memory.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time with an active write and no SQLite commit progress before degrading.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum wait for bounded store reads regardless of write health.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum wait for the append queue to drain to disk on process exit.
pub const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// Time from submission to writer selection for the last numbered batch.
    pub last_wait: Duration,
    /// Whether the queue reports degraded durability.
    pub degraded: bool,
}

pub(super) struct QueuedOp {
    blobs: Vec<(SessionId, String, Vec<u8>)>,
    pub(super) events: Vec<(SessionId, Envelope, String)>,
}

type Ack = oneshot::Sender<Result<Vec<Envelope>, StoreError>>;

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
    fn acknowledge(&mut self, committed: bool) {
        if let Some(tx) = self.waiter.take().filter(|tx| !tx.is_closed()) {
            let envelopes = if committed && let Some(op) = Arc::get_mut(&mut self.op) {
                op.events.drain(..).map(|(_, env, _)| env).collect()
            } else {
                self.op
                    .events
                    .iter()
                    .map(|(_, env, _)| env.clone())
                    .collect()
            };
            let _ = tx.send(Ok(envelopes));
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

struct LaneBudget {
    ops: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    max_bytes: u32,
}

impl LaneBudget {
    fn new(ops: usize, bytes: u32) -> Self {
        // Tokio caps the number of permits below u32::MAX on 32-bit hosts.
        let max_bytes = bytes.min(Semaphore::MAX_PERMITS as u32);
        Self {
            ops: Arc::new(Semaphore::new(ops)),
            bytes: Arc::new(Semaphore::new(max_bytes as usize)),
            max_bytes,
        }
    }
}

const MAX_TRACKED_SESSIONS: usize = 4096;

#[derive(Default)]
struct SessionSeqMap {
    seqs: HashMap<SessionId, u64>,
    floor: u64,
}

impl SessionSeqMap {
    fn get(&self, session: SessionId) -> u64 {
        self.seqs.get(&session).copied().unwrap_or(self.floor)
    }

    fn record(&mut self, session: SessionId, seq: u64) {
        if let Some(prev) = self.seqs.get_mut(&session) {
            *prev = (*prev).max(seq);
            return;
        }
        if self.seqs.len() >= MAX_TRACKED_SESSIONS
            && let Some((evict_id, evict_seq)) = self
                .seqs
                .iter()
                .min_by_key(|(_, s)| *s)
                .map(|(k, s)| (*k, *s))
        {
            self.floor = self.floor.max(evict_seq);
            self.seqs.remove(&evict_id);
        }
        self.seqs.insert(session, seq.max(self.floor));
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

#[derive(Default)]
struct QueueState {
    next_seq: u64,
    raw_tx_waiters: usize,
    raw_tx_active: bool,
    committed_seqs: SessionSeqMap,
    degraded: Option<String>,
    acknowledge_in_ram: bool,
    ever_degraded: Option<String>,
    flush_halted: Option<String>,
    identity_halted: Option<String>,
    // Numbered prefix: the active group and any acknowledged degraded tail.
    publishing: bool,
    queue: VecDeque<QueueEntry>,
    bulk: VecDeque<QueueEntry>,
    interactive: VecDeque<QueueEntry>,
    interactive_streak: usize,
    last_wait: Duration,
}

impl QueueState {
    fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.bulk.is_empty() && self.interactive.is_empty()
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

    fn number_next(&mut self) -> bool {
        let entry = if self.bulk.is_empty() || self.interactive_streak < INTERACTIVE_BURST {
            self.interactive.pop_front()
        } else {
            None
        };
        let mut entry = if let Some(entry) = entry {
            self.interactive_streak = (self.interactive_streak + 1).min(INTERACTIVE_BURST);
            entry
        } else if let Some(entry) = self.bulk.pop_front() {
            self.interactive_streak = 0;
            entry
        } else {
            return false;
        };
        self.last_wait = entry.submitted_at.elapsed();
        let Some(op) = Arc::get_mut(&mut entry.op) else {
            unreachable!("unnumbered queue entries own their payload");
        };
        for (_, env, _) in &mut op.events {
            self.next_seq += 1;
            env.seq = EventSeq(self.next_seq);
            env.ts_millis = now_millis();
        }
        self.queue.push_back(entry);
        true
    }
}

struct Inner {
    db_path: PathBuf,
    db_identity: FileIdentity,
    writer_pool: SqlitePool,
    wal: Arc<WalCheckpointer>,
    projections: Arc<ProjectionCache>,
    write_timeout: Duration,
    bulk_budget: LaneBudget,
    interactive_budget: LaneBudget,
    shutdown: Notify,
    state: Mutex<QueueState>,
    wake: Notify,
    queue_progress: Notify,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct DropStop(Arc<Inner>);

/// Active raw-transaction barrier held by [`crate::StoreTransaction`].
pub(crate) struct RawTxGuard {
    inner: Arc<Inner>,
    active: bool,
}

impl RawTxGuard {
    pub(crate) fn finish_commit(self, committed: &[(SessionId, Envelope)]) {
        let mut st = self.inner.state();
        for (session, env) in committed {
            st.next_seq = st.next_seq.max(env.seq.0);
            st.committed_seqs.record(*session, env.seq.0);
            self.inner.projections.apply_envelope(*session, env, false);
        }
    }

    // The single writer connection processes the dropped transaction's rollback
    // before this read. The barrier still prevents queue sequence assignment.
    pub(crate) async fn resolve_commit(
        self,
        committed: &[(SessionId, Envelope)],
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
                self.finish_commit(committed);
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
        if self.active {
            st.raw_tx_active = false;
            st.interactive_streak = 0;
        } else {
            st.raw_tx_waiters -= 1;
        }
        self.inner.queue_progress.notify_waiters();
        self.inner.wake.notify_one();
    }
}

/// Snapshot of per-session commit watermark and acknowledged queued tail captured at `begin_fold`.
pub(crate) struct FoldSnapshot {
    pub(crate) was_degraded: bool,
    t0_committed: u64,
    pre_tail: Vec<Envelope>,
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
            writer_pool,
            wal,
            projections,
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
            ..Default::default()
        };
        for entry in st.entries() {
            metrics.depth += 1;
            metrics.queued_bytes += entry.bytes;
            metrics.charged_bytes += entry.byte_budget.num_permits();
        }
        metrics
    }

    pub(crate) fn degraded_cached_projection(&self, session: SessionId) -> Option<Arc<Projection>> {
        let inner = &self.0.0;
        let st = inner.state();
        st.degraded.as_ref()?;
        let base = inner.projections.get(session)?;
        // The commit watermark advances before the writer runs reducers.
        // During that interval, a stale cached base needs a disk fold.
        if st.publishing && base.projection.last_seq < st.committed_seqs.get(session) {
            return None;
        }
        Some(base.projection)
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
                if st.is_empty() && st.flush_halted.is_none() {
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
                    if st.is_empty() && st.flush_halted.is_none() {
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
        #[cfg(test)]
        let started = Instant::now();
        let mut guard = {
            inner.state().raw_tx_waiters += 1;
            RawTxGuard {
                inner: Arc::clone(inner),
                active: false,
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
        #[cfg(test)]
        read_in_code_tests::record_raw_acquired(started);
        Ok((tx, guard))
    }

    /// Keep the acknowledged tail alive while a tree replay takes its SQL snapshot.
    pub(super) fn acknowledged_batches(&self) -> Vec<Arc<QueuedOp>> {
        self.0
            .0
            .state()
            .queue
            .iter()
            .filter(|entry| entry.cache_applied)
            .map(|entry| Arc::clone(&entry.op))
            .collect()
    }

    /// Snapshot acknowledged queued envelopes for `session` strictly after `after` in submission order.
    pub(crate) fn queued_envelopes_for(&self, session: SessionId, after: u64) -> Vec<Envelope> {
        collect_queued(&self.0.0.state(), session, after)
    }

    /// Return whether the acknowledged queue holds at least one event for `session`.
    pub(crate) fn has_queued_event(&self, session: SessionId) -> bool {
        let st = self.0.0.state();
        st.queue
            .iter()
            .filter(|entry| entry.cache_applied)
            .flat_map(|entry| entry.op.events.iter())
            .any(|(s, _, _)| *s == session)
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
    pub(crate) fn begin_fold(&self, session: SessionId) -> FoldSnapshot {
        let st = self.0.0.state();
        FoldSnapshot {
            was_degraded: st.degraded.is_some(),
            t0_committed: st.committed_seqs.get(session),
            pre_tail: collect_queued(&st, session, 0),
        }
    }

    /// Publish a prepared disk fold atomically with queue state and acknowledged queued tails.
    pub(crate) fn finish_fold(
        &self,
        session: SessionId,
        snapshot: FoldSnapshot,
        prepared: PreparedFold,
        persisted_seq: u64,
        unpersisted: u64,
    ) -> FoldOutcome {
        let fold_t = hya_proto::bench::phase::start();
        let outcome =
            self.finish_fold_inner(session, snapshot, prepared, persisted_seq, unpersisted);
        hya_proto::bench::phase::end(hya_proto::bench::phase::FOLD_LOCKED, fold_t);
        outcome
    }

    fn finish_fold_inner(
        &self,
        session: SessionId,
        snapshot: FoldSnapshot,
        prepared: PreparedFold,
        persisted_seq: u64,
        unpersisted: u64,
    ) -> FoldOutcome {
        let inner = &self.0.0;
        let st = inner.state();
        let degraded = st.degraded.is_some();
        let mut tail = snapshot.pre_tail;
        let pre_max = tail.last().map_or(0, |e| e.seq.0);
        let covered_max = prepared.final_seq().max(pre_max);
        let now_committed = st.committed_seqs.get(session);
        if now_committed > snapshot.t0_committed && now_committed > covered_max {
            let folded = inner.projections.finish_without_caching(prepared, &tail);
            let (next_persisted, next_unpersisted) = if folded.rebuilt {
                (0, folded.applied)
            } else {
                (persisted_seq, unpersisted.saturating_add(folded.applied))
            };
            return FoldOutcome::Uncached {
                folded,
                persisted_seq: next_persisted,
                unpersisted: next_unpersisted,
            };
        }
        for env in collect_queued(&st, session, pre_max) {
            tail.push(env);
        }
        let (folded, p, u) =
            inner
                .projections
                .advance(session, prepared, persisted_seq, unpersisted, &tail);
        FoldOutcome::Cached {
            folded,
            persisted_seq: p,
            unpersisted: u,
            allow_snapshot: !degraded,
        }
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
        let submit_t = hya_proto::bench::phase::start();
        let result = self.submit_inner(blobs, events, false).await;
        hya_proto::bench::phase::end(hya_proto::bench::phase::SUBMIT, submit_t);
        result
    }

    /// Submit one event using the reserved interactive lane.
    pub(crate) async fn submit_interactive(
        &self,
        session: SessionId,
        event: Event,
    ) -> Result<Vec<Envelope>, StoreError> {
        self.submit_inner(Vec::new(), vec![(session, event)], true)
            .await
    }

    async fn submit_inner(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    ) -> Result<Vec<Envelope>, StoreError> {
        if blobs.is_empty() && events.is_empty() {
            return Ok(Vec::new());
        }
        let submitted_at = Instant::now();
        let inner = &self.0.0;
        let budget = if interactive {
            &inner.interactive_budget
        } else {
            &inner.bulk_budget
        };
        let op_budget = Arc::clone(&budget.ops).acquire_owned().await.map_err(|_| {
            inner
                .state()
                .halt_error()
                .unwrap_or_else(|| sqlx::Error::WorkerCrashed.into())
        })?;
        // Measure before allocating serialized payloads so byte waiters keep
        // only their input events and blobs.
        let mut count = ByteCount(blobs.iter().map(|(_, _, content)| content.len()).sum());
        for (_, event) in &events {
            crate::validate_event_for_append(event)?;
            serde_json::to_writer(&mut count, event)?;
        }
        let bytes = count.0;
        let hash_bytes: usize = blobs.iter().map(|(_, hash, _)| hash.len()).sum();
        self.check_payload_bytes(bytes.saturating_add(hash_bytes))?;
        let charge = bytes.clamp(1, budget.max_bytes as usize) as u32;
        let byte_budget = Arc::clone(&budget.bytes)
            .acquire_many_owned(charge)
            .await
            .map_err(|_| {
                inner
                    .state()
                    .halt_error()
                    .unwrap_or_else(|| sqlx::Error::WorkerCrashed.into())
            })?;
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
        let entry = QueueEntry {
            op: Arc::new(QueuedOp {
                blobs,
                events: serialized,
            }),
            waiter: Some(tx),
            cache_applied: false,
            submitted_at,
            bytes,
            _op_budget: op_budget,
            byte_budget,
        };
        loop {
            let notified = inner.queue_progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = inner.state();
                if let Some(error) = st.halt_error() {
                    return Err(error);
                }
                if interactive || (!st.raw_tx_active && st.raw_tx_waiters == 0) {
                    if interactive {
                        st.interactive.push_back(entry);
                    } else {
                        st.bulk.push_back(entry);
                    }
                    if st.acknowledge_in_ram {
                        acknowledge_degraded(inner, &mut st);
                    }
                    break;
                }
            }
            notified.await;
        }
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

fn acknowledge_degraded(inner: &Inner, st: &mut QueueState) {
    if st.publishing {
        return;
    }
    while st.number_next() {}
    for entry in &mut st.queue {
        // Leave room for WAL frame and B-tree page/index overhead. Large
        // submissions need a durable result before publishing their effects
        // or the tail so they can never be RAM-acknowledged and later fail
        // to fit in an empty WAL.
        if estimated_wal_footprint(entry) >= inner.wal.ceiling() / 2 {
            break;
        }
        if !entry.cache_applied {
            entry.cache_applied = true;
            apply_cache(&inner.projections, &entry.op, true);
            entry.acknowledge(false);
        }
    }
}

fn degrade_locked(inner: &Inner, st: &mut QueueState, reason: &str) {
    let msg = sanitize_reason(reason);
    st.degraded.get_or_insert_with(|| msg.clone());
    st.ever_degraded.get_or_insert(msg);
    if !st.raw_tx_active {
        st.acknowledge_in_ram = true;
        acknowledge_degraded(inner, st);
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

fn apply_cache(cache: &ProjectionCache, op: &QueuedOp, init_on_create: bool) {
    for (session, env, _) in &op.events {
        cache.apply_envelope(*session, env, init_on_create);
    }
}

fn collect_queued(st: &QueueState, session: SessionId, after: u64) -> Vec<Envelope> {
    st.queue
        .iter()
        .filter(|entry| entry.cache_applied)
        .flat_map(|entry| entry.op.events.iter())
        .filter(|(s, env, _)| *s == session && env.seq.0 > after)
        .map(|(_, env, _)| env.clone())
        .collect()
}

fn queued_unpersisted_totals(st: &QueueState) -> (u64, u64) {
    let mut events: u64 = 0;
    let mut bytes: u64 = 0;
    for entry in st.entries() {
        events = events.saturating_add(entry.op.events.len() as u64);
        bytes = bytes.saturating_add(entry.bytes as u64);
    }
    (events, bytes)
}

type SubmissionResult = Result<(), StoreError>;

struct BatchCompletion {
    results: Vec<SubmissionResult>,
    halt: Option<String>,
}

enum BatchOutcome {
    Complete(BatchCompletion),
    IdentityHalted(String),
    Retry(String),
}

async fn run_writer_task(inner: &Inner) {
    let mut backoff = RETRY_BASE;
    let mut ops = Vec::with_capacity(MAX_GROUP_OPS);
    loop {
        if ops.is_empty() {
            let notified = inner.wake.notified();
            {
                let mut st = inner.state();
                if st.flush_halted.is_none() && !st.raw_tx_active {
                    // Recheck the raw barrier between selections to bound the
                    // interactive burst even within a group.
                    while st.queue.len() < MAX_GROUP_OPS
                        && !(st.raw_tx_waiters != 0 && st.raw_has_priority())
                        && st.number_next()
                    {}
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

        let tx_t = hya_proto::bench::phase::start();
        let executed = {
            let execute = async {
                match verify_file_identity(&inner.db_path, inner.db_identity) {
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
                    // A late commit can still succeed. Keep polling the same transaction.
                    execute.await
                }
            }
        };
        hya_proto::bench::phase::end(hya_proto::bench::phase::SQLITE_TX, tx_t);

        let reason = match executed {
            Ok(BatchOutcome::Complete(completion)) => {
                publish_batch(inner, &mut ops, completion);
                backoff = RETRY_BASE;
                continue;
            }
            Ok(BatchOutcome::IdentityHalted(reason)) => {
                halt_identity_locked(inner, &mut inner.state(), &reason);
                ops.clear();
                continue;
            }
            Ok(BatchOutcome::Retry(reason)) => reason,
            Err(error) if error.is_storage_fault() => error.to_string(),
            Err(error) => {
                // A failure of the transaction itself has no isolated submission
                // to reject. Preserve the outstanding prefix for reporting.
                halt_flusher_locked(inner, &mut inner.state(), &error.to_string());
                ops.clear();
                continue;
            }
        };
        // Entries never leave the numbered prefix during an attempt. Keep the
        // same group ahead of both lanes throughout backoff and recovery.
        degrade_locked(inner, &mut inner.state(), &reason);
        tokio::time::sleep(backoff).await;
        if inner.state().flush_halted.is_some() {
            ops.clear();
        }
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

fn publish_batch(inner: &Inner, ops: &mut Vec<Arc<QueuedOp>>, mut completion: BatchCompletion) {
    let mut apply = [false; MAX_GROUP_OPS];
    {
        let mut st = inner.state();
        st.publishing = true;
        for (i, (op, result)) in ops.iter().zip(&completion.results).enumerate() {
            if result.is_ok() {
                st.acknowledge_in_ram = false;
                apply[i] = !st.queue[i].cache_applied;
                for (session, env, _) in &op.events {
                    st.committed_seqs.record(*session, env.seq.0);
                }
            }
        }
        // Keep the active prefix in place until publication completes. Every
        // read starting after these watermarks can see the committed rows.
    }
    let apply_t = hya_proto::bench::phase::start();
    for (op, apply) in ops.iter().zip(apply) {
        if apply {
            apply_cache(&inner.projections, op, false);
        }
    }
    hya_proto::bench::phase::end(hya_proto::bench::phase::CACHE_APPLY, apply_t);
    // Return ownership to the queue before moving envelopes to the waiters.
    ops.clear();

    let mut st = inner.state();
    let mut retained = Vec::new();
    for result in completion.results {
        let Some(mut entry) = st.queue.pop_front() else {
            unreachable!("only the writer removes the active group");
        };
        match result {
            Ok(()) => entry.acknowledge(true),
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
    st.publishing = false;
    if let Some(reason) = completion.halt {
        halt_flusher_locked(inner, &mut st, &reason);
    } else if st.is_empty() && st.flush_halted.is_none() {
        st.acknowledge_in_ram = false;
        st.degraded = None;
    } else if st.acknowledge_in_ram {
        acknowledge_degraded(inner, &mut st);
    } else if st.queue.is_empty() && st.flush_halted.is_none() {
        st.degraded = None;
    }
    if st.is_empty() {
        st.interactive_streak = 0;
    }
    inner.queue_progress.notify_waiters();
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
        match execute_batch_on_disk(&inner.writer_pool, &inner.wal, &ops[..count], force).await {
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

async fn execute_batch_on_disk(
    pool: &SqlitePool,
    wal: &WalCheckpointer,
    ops: &[Arc<QueuedOp>],
    force: bool,
) -> Result<BatchCompletion, StoreError> {
    let mut conn = pool.acquire().await?;
    wal.prepare_write(force).await?;
    let mut verify = false;
    let mut optimistic = ops.len() > 1;
    let mut aborted = HashMap::new();
    loop {
        #[cfg(test)]
        let writer_start = Instant::now();
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        #[cfg(test)]
        read_in_code_tests::record_queued_acquired(
            writer_start,
            ops.iter().any(|op| !op.blobs.is_empty()),
        );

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
            return Ok(BatchCompletion {
                results,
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
                    results: (0..prefix).map(|_| Ok(())).collect(),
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

async fn write_batch(
    tx: &mut Transaction<'_, Sqlite>,
    ops: &[Arc<QueuedOp>],
    verify: bool,
    aborted: &HashMap<usize, StoreError>,
) -> Result<BatchAttempt, StoreError> {
    let mut results = Vec::with_capacity(ops.len());
    let mut failed_sessions = HashSet::new();
    let mut failed_created_sessions = HashSet::new();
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

        let failed_dependency = op
            .blobs
            .iter()
            .map(|(session, _, _)| session)
            .chain(op.events.iter().map(|(session, _, _)| session))
            .find(|session| failed_sessions.contains(*session))
            .or_else(|| {
                op.events.iter().find_map(|(_, env, _)| match &env.event {
                    Event::SessionCreated {
                        parent: Some(parent),
                        ..
                    } if failed_created_sessions.contains(parent) => Some(parent),
                    _ => None,
                })
            });

        let result = if let Some(error) = aborted.get(&i) {
            Err(error.clone())
        } else if let Some(session) = failed_dependency {
            Err(StoreError::InvalidEvent(format!(
                "an earlier submission in the same writer group failed for session {session}"
            )))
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
            failed_sessions.extend(op.blobs.iter().map(|(session, _, _)| *session));
            for (session, env, _) in &op.events {
                failed_sessions.insert(*session);
                if let Event::SessionCreated { session, .. } = env.event {
                    failed_created_sessions.insert(session);
                    failed_sessions.insert(session);
                }
            }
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
    for (session, hash, content) in &op.blobs {
        crate::file_blob::insert_file_blob(&mut **tx, *session, hash, content).await?;
    }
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
