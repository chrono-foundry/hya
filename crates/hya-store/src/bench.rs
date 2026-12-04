//! Runtime-gated lifecycle benchmark instrumentation (disabled by default).
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use libsqlite3_sys as ffi;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable or disable SQLite trace and projection-clone benchmark instrumentation.
///
/// Must be enabled before [`crate::SessionStore::connect`] so newly opened pool
/// connections install the SQLite trace hook.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    hya_native_v3_wire::domain::bench::set_enabled(enabled);
}

/// Return whether benchmark instrumentation is currently enabled.
#[inline]
#[must_use]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Scoped guard that enables benchmark instrumentation and restores the prior
/// state on drop.
pub struct BenchGuard {
    prev: bool,
}

impl Drop for BenchGuard {
    fn drop(&mut self) {
        set_enabled(self.prev);
    }
}

/// Enable benchmark instrumentation until the returned [`BenchGuard`] is dropped.
#[must_use]
pub fn enable() -> BenchGuard {
    let prev = ENABLED.swap(true, Ordering::Relaxed);
    hya_native_v3_wire::domain::bench::set_enabled(true);
    BenchGuard { prev }
}

/// Counts since process start. Only one benchmark may measure at a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// SQLite statements started, including transaction control.
    pub statements: u64,
    /// Committed transactions containing event appends.
    pub transactions: u64,
    /// Event rows appended in committed transactions.
    pub events: u64,
    /// UTF-8 bytes of committed event JSON payloads.
    pub bytes: u64,
    /// Number of whole-projection clones.
    pub projection_clones: u64,
    /// JSON-length proxy for payload copied by whole-projection clones.
    pub projection_clone_bytes: u64,
    /// Mail body UTF-8 bytes copied by MailMessage clones (including fan-out).
    pub mail_clone_bytes: u64,
}
static TOTAL: Mutex<Counts> = Mutex::new(Counts {
    statements: 0,
    transactions: 0,
    events: 0,
    bytes: 0,
    projection_clones: 0,
    projection_clone_bytes: 0,
    mail_clone_bytes: 0,
});

/// Snapshot without querying SQLite (observer reads do not affect counts).
pub fn snapshot() -> Counts {
    let total = *TOTAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (projection_clones, projection_clone_bytes, mail_clone_bytes) =
        hya_native_v3_wire::domain::bench::snapshot();
    Counts {
        projection_clones,
        projection_clone_bytes,
        mail_clone_bytes,
        ..total
    }
}

static READ_POOL_TIMING: AtomicBool = AtomicBool::new(false);
static READ_POOL_ACQUIRE: [AtomicU64; 101] = [const { AtomicU64::new(0) }; 101];

/// Enable timing of successful pool acquisitions on bounded store reads.
pub fn set_read_pool_timing(enabled: bool) {
    READ_POOL_TIMING.store(enabled, Ordering::Relaxed);
}

/// Cumulative acquire durations grouped in 10 µs buckets. Bucket 0 is
/// [0, 10) µs and bucket 100 includes all acquisitions of 1 ms or longer.
#[must_use]
pub fn read_pool_acquire_histogram() -> [u64; 101] {
    std::array::from_fn(|i| READ_POOL_ACQUIRE[i].load(Ordering::Relaxed))
}

pub(crate) fn start_read_pool_acquire() -> Option<Instant> {
    READ_POOL_TIMING.load(Ordering::Relaxed).then(Instant::now)
}

pub(crate) fn record_read_pool_acquire(started: Option<Instant>) {
    if let Some(started) = started {
        let bucket = (started.elapsed().as_micros() / 10).min(100) as usize;
        READ_POOL_ACQUIRE[bucket].fetch_add(1, Ordering::Relaxed);
    }
}

static COMMIT_TIMING_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable writer COMMIT timing on file stores opened after this call.
pub fn set_commit_timing(enabled: bool) {
    COMMIT_TIMING_ENABLED.store(enabled, Ordering::Relaxed);
}

pub(crate) fn commit_timing_enabled() -> bool {
    COMMIT_TIMING_ENABLED.load(Ordering::Relaxed)
}

/// Cumulative SQLite worker time spent executing writer COMMIT statements.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommitTiming {
    /// Number of measured COMMIT statements.
    pub commits: u64,
    /// Number of COMMIT statements that took strictly over 1 ms.
    pub slow_commits: u64,
    /// Total elapsed nanoseconds across COMMIT statements.
    pub nanos: u64,
    /// Nanoseconds spent in the COMMIT statements that took over 1 ms.
    pub slow_nanos: u64,
}

static COMMIT_TIMING: Mutex<CommitTiming> = Mutex::new(CommitTiming {
    commits: 0,
    slow_commits: 0,
    nanos: 0,
    slow_nanos: 0,
});

/// Snapshot the writer timers without querying SQLite.
pub fn commit_timing() -> CommitTiming {
    *COMMIT_TIMING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct TraceState {
    lifecycle: bool,
    time_commit: bool,
    pending: Mutex<Pending>,
}

#[derive(Default)]
struct Pending {
    events: u64,
    bytes: u64,
    savepoint: (u64, u64),
    commit_started: Option<Instant>,
}

// SQLite invokes this on its connection worker, serially. The commit-hook closure
// owns the Arc until connection close; the trace pointer borrows that allocation.
unsafe extern "C" fn trace(
    kind: u32,
    context: *mut c_void,
    statement: *mut c_void,
    detail: *mut c_void,
) -> i32 {
    unsafe {
        let state = &*context.cast::<TraceState>();
        let pending = &state.pending;
        let statement = statement.cast::<ffi::sqlite3_stmt>();
        let sql = ffi::sqlite3_sql(statement);
        if sql.is_null() {
            return 0;
        }
        let sql = CStr::from_ptr(sql).to_bytes();
        let sql = sql.strip_suffix(b";").unwrap_or(sql);
        if state.time_commit && sql == b"COMMIT" {
            let mut p = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if kind == ffi::SQLITE_TRACE_STMT as u32 {
                p.commit_started = Some(Instant::now());
            } else if kind == ffi::SQLITE_TRACE_PROFILE as u32
                && let Some(started) = p.commit_started.take()
            {
                let nanos = started.elapsed().as_nanos() as u64;
                let mut times = COMMIT_TIMING
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                times.commits += 1;
                times.nanos += nanos;
                if nanos > 1_000_000 {
                    times.slow_commits += 1;
                    times.slow_nanos += nanos;
                }
            }
        }
        if !state.lifecycle {
            return 0;
        }
        if kind == ffi::SQLITE_TRACE_STMT as u32 {
            // SQLite reports trigger subprograms against the parent statement.
            if CStr::from_ptr(detail.cast()).to_bytes().starts_with(b"--") {
                return 0;
            }
            TOTAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .statements += 1;
            // Optimistic inserts have no RETURNING rows. Count each top-level
            // attempt once. Any failed or short insert rolls back the group.
            if sql.starts_with(b"INSERT INTO event_log ") && sql.ends_with(b")") {
                count_insert(pending, statement);
            }
        } else if kind == ffi::SQLITE_TRACE_ROW as u32 && sql.starts_with(b"INSERT INTO event_log ")
        {
            count_insert(pending, statement);
        } else if kind != ffi::SQLITE_TRACE_PROFILE as u32 {
            return 0;
        } else if sql == b"SAVEPOINT append_op" {
            let mut p = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            p.savepoint = (p.events, p.bytes);
        } else if sql == b"ROLLBACK TO SAVEPOINT append_op" {
            let mut p = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (p.events, p.bytes) = p.savepoint;
        } else if sql == b"COMMIT" {
            let mut p = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if p.events > 0 && ffi::sqlite3_get_autocommit(ffi::sqlite3_db_handle(statement)) != 0 {
                let mut total = TOTAL
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                total.transactions += 1;
                total.events += p.events;
                total.bytes += p.bytes;
                *p = Pending::default();
            }
        }
    }
    0
}

fn count_insert(pending: &Mutex<Pending>, statement: *mut ffi::sqlite3_stmt) {
    // The callback runs with a live statement. SQLite owns the expanded
    // string until we release it with sqlite3_free.
    unsafe {
        let expanded = ffi::sqlite3_expanded_sql(statement);
        if expanded.is_null() {
            return;
        }
        let text = CStr::from_ptr(expanded).to_string_lossy();
        let values = text.split_once("VALUES (").map_or("", |(_, values)| values);
        let mut literals = values.split('\'');
        let _ = literals.next();
        let mut events = 0;
        let mut bytes = 0;
        while literals.next().is_some() {
            // Each tuple has one quoted blob ID and one quoted JSON payload.
            let _ = literals.next();
            events += 1;
            while let Some(fragment) = literals.next() {
                bytes += fragment.len() as u64;
                match literals.next() {
                    Some("") => bytes += 1, // SQL escapes a quote as ''.
                    _ => break,
                }
            }
        }
        let mut pending = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.events += events;
        pending.bytes += bytes;
        ffi::sqlite3_free(expanded.cast());
    }
}

pub(crate) async fn install(
    connection: &mut sqlx::SqliteConnection,
    lifecycle: bool,
    time_commit: bool,
) -> Result<(), sqlx::Error> {
    let mut handle = connection.lock_handle().await?;
    let state = Arc::new(TraceState {
        lifecycle,
        time_commit,
        pending: Mutex::new(Pending::default()),
    });
    let pointer = Arc::as_ptr(&state).cast_mut().cast();
    if lifecycle {
        let rollback = Arc::clone(&state);
        handle.set_rollback_hook(move || {
            let mut pending = rollback
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.events = 0;
            pending.bytes = 0;
            pending.savepoint = (0, 0);
        });
    }
    handle.set_commit_hook(move || {
        let _keep_alive = &state;
        true
    });
    let mut mask = ffi::SQLITE_TRACE_STMT | ffi::SQLITE_TRACE_PROFILE;
    if lifecycle {
        mask |= ffi::SQLITE_TRACE_ROW;
    }
    unsafe {
        ffi::sqlite3_trace_v2(
            handle.as_raw_handle().as_ptr(),
            mask as u32,
            Some(trace),
            pointer,
        );
    }
    Ok(())
}

/// Open every pool connection before a measured phase; excludes lazy setup noise.
pub async fn warm(store: &crate::SessionStore) -> Result<(), sqlx::Error> {
    drop(store.writer_pool.acquire().await?);
    let reader_slots = store.read_pool.options().get_max_connections() as usize;
    let mut readers = Vec::with_capacity(reader_slots);
    for _ in 0..reader_slots {
        readers.push(store.read_pool.acquire().await?);
    }
    drop(readers);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn counts_committed_payloads_and_discards_rollbacks()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = crate::file_store_test_lock().await;
        let _bench = super::enable();
        let path = std::env::temp_dir().join(format!(
            "hya-counter-{}.db",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let store = crate::SessionStore::connect(path.to_str().ok_or("path")?).await?;
        super::warm(&store).await?;
        let before_sql = super::snapshot();
        sqlx::raw_sql("SELECT 1; SELECT 2;")
            .execute(&store.writer_pool)
            .await?;
        assert_eq!(super::snapshot().statements - before_sql.statements, 2);
        let session = hya_native_v3_wire::domain::SessionId::new();
        let event = hya_native_v3_wire::domain::Event::SessionCreated {
            session,
            parent: None,
            agent: "bench".into(),
            model: "fake".into(),
            workdir: "é's workspace".into(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        };
        let before = super::snapshot();
        store
            .append_events(session, vec![event.clone(), event.clone()])
            .await?;
        let after = super::snapshot();
        assert_eq!(after.transactions - before.transactions, 1);
        assert_eq!(after.events - before.events, 2);
        assert_eq!(
            after.bytes - before.bytes,
            2 * serde_json::to_vec(&event)?.len() as u64
        );
        let mut tx = store.begin_transaction().await?;
        crate::append_event_in_transaction(&mut tx, session, event).await?;
        tx.rollback().await?;
        let rolled_back = super::snapshot();
        assert_eq!(rolled_back.events, after.events);
        assert_eq!(rolled_back.bytes, after.bytes);
        store.writer_pool.close().await;
        store.read_pool.close().await;
        drop(store);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn disabled_by_default_skips_tracing_and_projection_clone_counting()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = crate::file_store_test_lock().await;
        assert!(!super::is_enabled());
        assert!(!hya_native_v3_wire::domain::bench::is_enabled());
        let before = super::snapshot();
        let _cloned = hya_native_v3_wire::domain::Projection::default().clone();
        let path = std::env::temp_dir().join(format!(
            "hya-counter-disabled-{}.db",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let store = crate::SessionStore::connect(path.to_str().ok_or("path")?).await?;
        super::warm(&store).await?;
        sqlx::raw_sql("SELECT 1;")
            .execute(&store.writer_pool)
            .await?;
        let after = super::snapshot();
        assert_eq!(after.statements, before.statements);
        assert_eq!(after.projection_clones, before.projection_clones);
        store.writer_pool.close().await;
        store.read_pool.close().await;
        drop(store);
        std::fs::remove_file(path)?;
        Ok(())
    }
}
