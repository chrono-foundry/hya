#![allow(clippy::unwrap_used)]

use super::*;
use crate::SessionStore;
use hya_native_v3_wire::domain::{MessageId, PartId, ProjectId, Role, SessionKind, ToolCallId};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::hint::black_box;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

const SAMPLES: usize = 5;

// Track Rust allocation requests on the current-thread test runtime. SQLite
// and SQLx worker threads use a separate workload and are outside this count.
thread_local! {
    static ALLOCATED: Cell<Option<(i64, u64)>> = const { Cell::new(None) };
    static COMMITS: RefCell<Option<Vec<Commit>>> = const { RefCell::new(None) };
}

pub(super) fn count_allocations(run: impl FnOnce()) -> u64 {
    ALLOCATED.set(Some((0, 0)));
    run();
    ALLOCATED.replace(None).unwrap().1
}

struct Allocator;
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

fn allocated(delta: i64) {
    ALLOCATED.with(|count| {
        if let Some((net, gross)) = count.get() {
            count.set(Some((net + delta, gross + delta.max(0) as u64)));
        }
    });
}

unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size() as i64);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        allocated(-(layout.size() as i64));
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[derive(Clone, Copy)]
pub(super) struct Commit {
    seconds: f64,
    writer_seconds: f64,
    wal_pages: i32,
    checkpoint: bool,
}

static WAL_PAGES: AtomicI32 = AtomicI32::new(0);
static CHECKPOINT_NS: AtomicU64 = AtomicU64::new(0);
static CHECKPOINT_LIMIT: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn wal_probe(
    _: *mut std::ffi::c_void,
    db: *mut libsqlite3_sys::sqlite3,
    name: *const std::ffi::c_char,
    pages: i32,
) -> i32 {
    WAL_PAGES.store(pages, Ordering::Relaxed);
    let limit = CHECKPOINT_LIMIT.load(Ordering::Relaxed);
    if limit > 0 && pages >= limit {
        let start = Instant::now();
        // SQLite's default autocheckpoint uses PASSIVE on the committing database.
        unsafe {
            libsqlite3_sys::sqlite3_wal_checkpoint_v2(
                db,
                name,
                libsqlite3_sys::SQLITE_CHECKPOINT_PASSIVE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        CHECKPOINT_NS.store(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    libsqlite3_sys::SQLITE_OK
}

pub(super) fn record_commit(writer: Instant, commit: Instant) {
    let end = Instant::now();
    COMMITS.with_borrow_mut(|rows| {
        if let Some(rows) = rows {
            rows.push(Commit {
                seconds: (end - commit).as_secs_f64(),
                writer_seconds: (end - writer).as_secs_f64(),
                wal_pages: WAL_PAGES.swap(0, Ordering::Relaxed),
                checkpoint: CHECKPOINT_NS.swap(0, Ordering::Relaxed) != 0,
            });
        }
    });
}

struct Db(std::path::PathBuf);
impl Db {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("hya-ht04-{}", SessionId::new()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> std::path::PathBuf {
        self.0.join("bench.db")
    }

    async fn open() -> (Self, crate::SessionStore) {
        let db = Self::new();
        let store = crate::SessionStore::connect_with_write_timeout(
            db.path().to_str().unwrap(),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        (db, store)
    }
}
impl Drop for Db {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn created(session: SessionId, project: Option<ProjectId>) -> Event {
    Event::SessionCreated {
        session,
        parent: None,
        agent: "build".into(),
        model: "fake".into(),
        workdir: ".".into(),
        project,
        kind: SessionKind::Project,
    }
}

fn started(session: SessionId, message: MessageId) -> Event {
    Event::MessageStarted {
        session,
        message,
        role: Role::Assistant,
        agent: None,
        model: None,
    }
}

fn delta(session: SessionId, message: MessageId, part: PartId, bytes: usize) -> Event {
    Event::TextDelta {
        session,
        message,
        part,
        delta: "x".repeat(bytes),
    }
}

fn percentile(values: &[f64], p: f64) -> f64 {
    values[((values.len() as f64 * p).ceil() as usize).max(1) - 1]
}

#[tokio::test]
#[ignore = "serial release baseline"]
async fn read_in_code_wal_tail() {
    for sample in 0..SAMPLES {
        for (mode, limit) in [("default", 1000), ("traced", 1000), ("disabled", 0)] {
            let (_db, store) = Db::open().await;
            let session = SessionId::new();
            let message = MessageId::new();
            let part = PartId::new();
            store
                .append_events(
                    session,
                    vec![
                        created(session, None),
                        started(session, message),
                        Event::TextStart {
                            session,
                            message,
                            part,
                        },
                    ],
                )
                .await
                .unwrap();
            // This historical experiment compares the old autocheckpoint modes
            // in isolation from the production background worker.
            store.write_queue.as_ref().unwrap().0.0.wal.stop();
            let mut conn = store.writer_pool.acquire().await.unwrap();
            sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
                .execute(&mut *conn)
                .await
                .unwrap();
            sqlx::query(&format!("PRAGMA wal_autocheckpoint = {limit}"))
                .execute(&mut *conn)
                .await
                .unwrap();
            if mode != "default" {
                sqlx::query("PRAGMA wal_autocheckpoint = 0")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                CHECKPOINT_LIMIT.store(limit, Ordering::Relaxed);
                let mut handle = conn.lock_handle().await.unwrap();
                // The connection stays open on this one-connection pool.
                unsafe {
                    libsqlite3_sys::sqlite3_wal_hook(
                        handle.as_raw_handle().as_ptr(),
                        Some(wal_probe),
                        std::ptr::null_mut(),
                    );
                }
            }
            drop(conn);
            let event = delta(session, message, part, 8192);
            COMMITS.set(Some(Vec::with_capacity(1600)));
            for _ in 0..1600 {
                store.append_event(session, &event).await.unwrap();
            }
            let commits = COMMITS.take().unwrap();
            assert_eq!(commits.len(), 1600);
            assert!(commits.iter().all(|c| c.wal_pages > 0) || mode == "default");
            let writer_seconds: f64 = commits.iter().map(|c| c.writer_seconds).sum();
            let slow: Vec<_> = commits.iter().filter(|c| c.seconds > 0.005).collect();
            let checkpoints: Vec<_> = commits.iter().filter(|c| c.checkpoint).collect();
            let checkpoint_ms: f64 = checkpoints.iter().map(|c| c.seconds * 1000.).sum();
            let slow_share = slow.iter().map(|c| c.seconds).sum::<f64>() / writer_seconds;
            let mut ms: Vec<_> = commits.iter().map(|c| c.seconds * 1000.).collect();
            ms.sort_by(f64::total_cmp);
            println!(
                "wal sample={sample} mode={mode} p50_ms={:.6} p99_ms={:.6} p999_ms={:.6} max_ms={:.6} slow_pct={:.6} slow_writer_pct={:.6} checkpoints={} checkpoint_commit_mean_ms={:.6} checkpoint_pages_min={} checkpoint_pages_max={} peak_pages={} slow_on_checkpoint={}",
                percentile(&ms, 0.50),
                percentile(&ms, 0.99),
                percentile(&ms, 0.999),
                ms.last().unwrap(),
                slow.len() as f64 * 100. / ms.len() as f64,
                slow_share * 100.,
                checkpoints.len(),
                checkpoint_ms / checkpoints.len().max(1) as f64,
                checkpoints.iter().map(|c| c.wal_pages).min().unwrap_or(0),
                checkpoints.iter().map(|c| c.wal_pages).max().unwrap_or(0),
                commits.iter().map(|c| c.wal_pages).max().unwrap(),
                slow.iter().filter(|c| c.checkpoint).count(),
            );
            assert!(matches!(store.health(), StoreHealth::Healthy));
            store.writer_pool.close().await;
        }
    }
}

#[tokio::test]
#[ignore = "serial release baseline"]
async fn read_in_code_projection_cache() {
    for sample in 0..SAMPLES {
        let (_db, store) = Db::open().await;
        let sessions: Vec<_> = (0..1000).map(|_| SessionId::new()).collect();
        let history = sessions
            .iter()
            .flat_map(|&session| {
                let message = MessageId::new();
                let part = PartId::new();
                [
                    created(session, None),
                    started(session, message),
                    Event::TextStart {
                        session,
                        message,
                        part,
                    },
                ]
                .into_iter()
                .chain((0..24).map(move |_| delta(session, message, part, 256)))
                .map(move |event| (session, event))
            })
            .collect();
        store.append_events_batch(history).await.unwrap();
        for count in [128, 256, 512, 1000] {
            let cumulative: Vec<f64> = (1..=count)
                .scan(0., |total, rank| {
                    *total += 1. / rank as f64;
                    Some(*total)
                })
                .collect();
            for zipf in [false, true] {
                store.projections.remove_all(sessions.iter().copied());
                let mut state = 0xa30bf1c97e109479_u64 + sample as u64;
                let mut hits = Vec::new();
                let mut misses = Vec::new();
                for i in 0..6000 {
                    // xorshift64, using the high 53 bits for a uniform variate.
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let u = (state >> 11) as f64 / (1_u64 << 53) as f64;
                    let idx = if zipf {
                        cumulative.partition_point(|p| *p <= u * cumulative[count - 1])
                    } else {
                        (u * count as f64) as usize
                    };
                    let session = sessions[idx];
                    let hit = store.projections.get(session).is_some();
                    let start = Instant::now();
                    let projection = store.read_projection_shared(session).await.unwrap();
                    let us = start.elapsed().as_secs_f64() * 1e6;
                    assert!(projection.last_seq > 0);
                    if i >= 2000 {
                        if hit {
                            hits.push(us);
                        } else {
                            misses.push(us);
                        }
                    }
                }
                hits.sort_by(f64::total_cmp);
                misses.sort_by(f64::total_cmp);
                let mut all = hits.clone();
                all.extend(&misses);
                all.sort_by(f64::total_cmp);
                println!(
                    "cache sample={sample} sessions={count} zipf={zipf} miss_pct={:.4} p50_us={:.4} p99_us={:.4} hit_p50_us={:.4} miss_p50_us={:.4}",
                    misses.len() as f64 * 100. / all.len() as f64,
                    percentile(&all, 0.50),
                    percentile(&all, 0.99),
                    percentile(&hits, 0.50),
                    if misses.is_empty() {
                        0.
                    } else {
                        percentile(&misses, 0.50)
                    }
                );
            }
        }
        store.writer_pool.close().await;
    }
}

#[test]
#[ignore = "serial release baseline"]
fn read_in_code_projection_cow() {
    for sample in 0..SAMPLES {
        for bytes in [8192, 131072] {
            for held in [false, true] {
                let cache = ProjectionCache::new();
                let session = SessionId::new();
                let message = MessageId::new();
                let part = PartId::new();
                for (i, event) in [
                    created(session, None),
                    started(session, message),
                    Event::TextStart {
                        session,
                        message,
                        part,
                    },
                    delta(session, message, part, bytes),
                ]
                .into_iter()
                .enumerate()
                {
                    cache.apply_envelope(
                        session,
                        &Envelope {
                            seq: EventSeq(i as u64 + 1),
                            ts_millis: 0,
                            event,
                        },
                        true,
                    );
                }
                let mut ns = 0.;
                let mut gross = 0;
                for seq in 5..1005 {
                    let reader = held.then(|| cache.get(session).unwrap().projection);
                    let event = Envelope {
                        seq: EventSeq(seq),
                        ts_millis: 0,
                        event: Event::TextEnd {
                            session,
                            message,
                            part,
                        },
                    };
                    ALLOCATED.set(Some((0, 0)));
                    let start = Instant::now();
                    cache.apply_envelope(session, &event, false);
                    ns += start.elapsed().as_secs_f64() * 1e9;
                    gross += ALLOCATED.take().unwrap().1;
                    if let Some(previous) = reader {
                        assert_eq!(previous.last_seq, seq - 1);
                    }
                }
                assert_eq!(cache.get(session).unwrap().projection.last_seq, 1004);
                println!(
                    "cow sample={sample} text_bytes={bytes} held={held} ns={:.3} allocated_bytes={:.3}",
                    ns / 1000.,
                    gross as f64 / 1000.
                );
            }
        }
    }
}

struct QueryWork {
    query: String,
    vm_steps: i32,
    fullscan_steps: i32,
    sorts: i32,
}

static QUERY_WORK: Mutex<Option<Vec<QueryWork>>> = Mutex::new(None);

unsafe extern "C" fn capture_query_work(
    _: u32,
    _: *mut std::ffi::c_void,
    statement: *mut std::ffi::c_void,
    _: *mut std::ffi::c_void,
) -> i32 {
    use libsqlite3_sys as sqlite;
    let statement = statement.cast();
    // The profile callback runs after SQLite finishes the actual prepared statement.
    unsafe {
        let sql = std::ffi::CStr::from_ptr(sqlite::sqlite3_sql(statement)).to_bytes();
        if !(sql.starts_with(b"SELECT e.session_id, MIN")
            || sql.starts_with(b"SELECT id, last_event_ts FROM session")
            || sql.starts_with(b"SELECT session_id, ts, path, created"))
        {
            return 0;
        }
        // Reset counters even during the warm/timing passes: SQLx reuses statements.
        let vm_steps = sqlite::sqlite3_stmt_status(statement, sqlite::SQLITE_STMTSTATUS_VM_STEP, 1);
        let fullscan_steps =
            sqlite::sqlite3_stmt_status(statement, sqlite::SQLITE_STMTSTATUS_FULLSCAN_STEP, 1);
        let sorts = sqlite::sqlite3_stmt_status(statement, sqlite::SQLITE_STMTSTATUS_SORT, 1);
        if let Ok(mut guard) = QUERY_WORK.lock()
            && let Some(rows) = guard.as_mut()
        {
            let expanded = sqlite::sqlite3_expanded_sql(statement);
            if !expanded.is_null() {
                let query = std::ffi::CStr::from_ptr(expanded)
                    .to_string_lossy()
                    .into_owned();
                sqlite::sqlite3_free(expanded.cast());
                rows.push(QueryWork {
                    query,
                    vm_steps,
                    fullscan_steps,
                    sorts,
                });
            }
        }
    }
    0
}

async fn pre_index_db() -> (Db, sqlx::SqliteConnection) {
    use sqlx::Connection as _;

    let db = Db::new();
    let mut conn = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db.path())
            .create_if_missing(true),
    )
    .await
    .unwrap();
    // Migrations 1-4 only: the schema before the project-change indexes.
    crate::embedded_migrator(&crate::connect::STORE_MIGRATIONS[..4])
        .await
        .unwrap()
        .run(&mut conn)
        .await
        .unwrap();
    (db, conn)
}

async fn insert_log(conn: &mut sqlx::SqliteConnection, session: SessionId, event: &Event, ts: i64) {
    sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, ?)")
        .bind(session.storage_key())
        .bind(serde_json::to_string(event).unwrap())
        .bind(ts)
        .execute(conn)
        .await
        .unwrap();
}

fn changed(session: SessionId, paths: &[(&str, bool)]) -> Event {
    Event::FilesChanged {
        session,
        message: MessageId::new(),
        call: None,
        files: paths
            .iter()
            .map(|(path, created)| hya_native_v3_wire::domain::FileChange {
                path: (*path).into(),
                before: if *created {
                    hya_native_v3_wire::domain::FileState::Absent
                } else {
                    hya_native_v3_wire::domain::FileState::Stored {
                        hash: "hash".into(),
                        size: 1,
                    }
                },
                observed: false,
            })
            .collect(),
    }
}

#[tokio::test]
async fn project_changes_migrates_v2_and_preserves_read_only_results() {
    let (db, mut conn) = pre_index_db().await;
    let path = db.path();
    let path = path.to_str().unwrap();
    let project = ProjectId::new();
    let a = SessionId::new();
    let b = SessionId::new();
    let outsider = SessionId::new();
    let empty = SessionId::new();
    for (session, project, parent) in [
        (a, project, None),
        (b, project, Some(a)),
        (outsider, ProjectId::new(), None),
        (empty, project, None),
    ] {
        sqlx::query(
            "INSERT INTO session (id, parent_id, agent, model, workdir, created_at, updated_at, project_id)
             VALUES (?, ?, 'bench', 'bench', '/', 1, 100, ?)",
        )
        .bind(session.storage_key())
        .bind(parent.as_ref().map(SessionId::storage_key))
        .bind(project.to_string())
        .execute(&mut conn)
        .await
        .unwrap();
        if session != empty {
            insert_log(&mut conn, session, &created(session, Some(project)), 1).await;
        }
    }
    for (session, ts, files) in [
        (a, 30, &[("/shared", true), ("/z", true), ("/a", true)][..]),
        (b, 30, &[("/shared", false), ("/shared", true)][..]),
        (a, 20, &[("/shared", false)][..]),
        (outsider, 80, &[("/shared", true)][..]),
    ] {
        insert_log(&mut conn, session, &changed(session, files), ts).await;
    }
    drop(conn);

    async fn results(
        store: &SessionStore,
        project: ProjectId,
        exclude: Option<SessionId>,
    ) -> hya_native_v3_wire::domain::ProjectChanges {
        hya_native_v3_wire::domain::ProjectChanges {
            sessions: store
                .project_session_changes(project, 30, 200, exclude)
                .await
                .unwrap(),
            files: store
                .project_file_changes(project, 30, 200, exclude)
                .await
                .unwrap(),
        }
    }

    let legacy = SessionStore::connect_read_only(path).await.unwrap();
    assert!(!legacy.project_changes_indexed);
    let before = results(&legacy, project, None).await;
    let excluded = results(&legacy, project, Some(b)).await;
    assert_eq!(before.sessions.len(), 2);
    assert!(before.sessions.iter().all(|s| s.updated_ms == 30));
    assert!(before.sessions[0].session.storage_key() > before.sessions[1].session.storage_key());
    assert_eq!(
        before
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.session, f.created))
            .collect::<Vec<_>>(),
        [("/a", a, true), ("/shared", b, false), ("/z", a, true)],
    );
    assert_eq!(excluded.sessions[0].session, a);
    assert!(excluded.files.iter().all(|f| f.session == a && f.created));
    drop(legacy);

    let writer = SessionStore::connect(path).await.unwrap();
    let reader = SessionStore::connect_read_only(path).await.unwrap();
    assert!(reader.project_changes_indexed);
    for store in [&writer, &reader] {
        assert_eq!(results(store, project, None).await, before);
        assert_eq!(results(store, project, Some(b)).await, excluded);
        assert_eq!(
            store
                .project_session_changes(project, 30, 0, None)
                .await
                .unwrap(),
            before.sessions[..1]
        );
        assert_eq!(
            store
                .project_file_changes(project, 31, 200, None)
                .await
                .unwrap(),
            []
        );
    }

    let (_, appended_at) = writer
        .append_event(a, &changed(a, &[("/shared", true)]))
        .await
        .unwrap();
    // A later sequence with an older timestamp must lose to the newest timestamp.
    let mut tx = writer
        .writer_pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    insert_log(&mut tx, a, &changed(a, &[("/shared", false)]), 29).await;
    let after_old_append: (i64, i64, bool) = sqlx::query_as(
        "SELECT s.last_event_ts, f.ts, f.created FROM session s
         JOIN session_file_change f ON f.session_id = s.id
         WHERE s.id = ? AND f.path = '/shared'",
    )
    .bind(a.storage_key())
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(after_old_append, (appended_at, appended_at, true));
    tx.rollback().await.unwrap(); // Keep sequence ownership with the application writer.
    let newest = results(&reader, project, None).await;
    assert_eq!(newest.sessions[0].session, a);
    assert_eq!(newest.sessions[0].updated_ms, appended_at);
    assert_eq!(newest.files[0].session, a);
    assert!(newest.files[0].created);

    writer.delete_session(a).await.unwrap();
    assert_eq!(
        results(&reader, project, None).await,
        hya_native_v3_wire::domain::ProjectChanges::default()
    );
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM session_file_change")
        .fetch_one(&reader.read_pool)
        .await
        .unwrap();
    assert_eq!(
        remaining, 1,
        "only the unrelated Project's file row remains"
    );
}

async fn seed_project(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
    sessions: &[SessionId],
    events_per_session: i64,
) {
    let mut tx = sqlx::Connection::begin(conn).await.unwrap();
    for (i, &session) in sessions.iter().enumerate() {
        sqlx::query(
            "INSERT INTO session (id, agent, model, workdir, created_at, updated_at, project_id)
             VALUES (?, 'bench', 'bench', '/', 1, 1, ?)",
        )
        .bind(session.storage_key())
        .bind(project.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        insert_log(&mut tx, session, &created(session, Some(project)), 1).await;
        if i < 50 {
            let path = format!("/bench/{i}");
            insert_log(&mut tx, session, &changed(session, &[(&path, true)]), 100).await;
        }
        let title = Event::SessionTitled {
            session,
            title: "bench".into(),
        };
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < ?)
             INSERT INTO event_log (session_id, payload, ts)
             SELECT ?, ?, 100 FROM n",
        )
        .bind(events_per_session)
        .bind(session.storage_key())
        .bind(serde_json::to_string(&title).unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

async fn measure_project_queries(store: &SessionStore, project: ProjectId) -> [i32; 2] {
    let mut readers = Vec::new();
    for _ in 0..store.read_pool.options().get_max_connections() {
        let mut conn = store.read_pool.acquire().await.unwrap();
        {
            let mut handle = conn.lock_handle().await.unwrap();
            // Capture the statements executed by the public read methods.
            unsafe {
                libsqlite3_sys::sqlite3_trace_v2(
                    handle.as_raw_handle().as_ptr(),
                    libsqlite3_sys::SQLITE_TRACE_PROFILE as u32,
                    Some(capture_query_work),
                    std::ptr::null_mut(),
                );
            }
        }
        readers.push(conn);
    }
    for reader in &mut readers {
        reader.return_to_pool().await;
    }
    *QUERY_WORK.lock().unwrap() = Some(Vec::new());
    let sessions = store
        .project_session_changes(project, 100, 50, None)
        .await
        .unwrap();
    let files = store
        .project_file_changes(project, 100, 50, None)
        .await
        .unwrap();
    assert_eq!((sessions.len(), files.len()), (50, 50));
    let observed = QUERY_WORK.lock().unwrap().take().unwrap();
    let [sessions, files] = observed.as_slice() else {
        panic!("expected both Project queries in the trace");
    };
    [sessions.vm_steps, files.vm_steps]
}

#[tokio::test]
async fn indexed_project_queries_ignore_non_file_event_volume() {
    let mut measurements = Vec::new();
    let project = ProjectId::new();
    let sessions: Vec<_> = (0..1_000).map(|_| SessionId::new()).collect();
    for events_per_session in [100, 1_000] {
        let (db, mut conn) = pre_index_db().await;
        seed_project(&mut conn, project, &sessions, events_per_session).await;
        drop(conn);
        let path = db.path();
        let path = path.to_str().unwrap();
        let legacy = SessionStore::connect_read_only(path).await.unwrap();
        let before = measure_project_queries(&legacy, project).await;
        drop(legacy);

        let writer = SessionStore::connect(path).await.unwrap();
        let migrated = SessionStore::connect_read_only(path).await.unwrap();
        let after = measure_project_queries(&migrated, project).await;
        println!(
            "non_file_events={} legacy_vm_steps={before:?} indexed_vm_steps={after:?}",
            1_000 * events_per_session
        );
        assert!(before[0] > after[0] * 10 && before[1] > after[1] * 10);
        measurements.push(after);
        drop(writer);
    }
    assert_eq!(measurements[0], measurements[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "serial wall-clock acceptance benchmark"]
async fn residual_read_pool_p99_with_wal_truncate() {
    const CLIENTS: usize = 12;
    let (db, mut conn) = pre_index_db().await;
    let project = ProjectId::new();
    let sessions: Arc<[_]> = (0..1_000).map(|_| SessionId::new()).collect();
    seed_project(&mut conn, project, &sessions, 1_000).await;
    drop(conn);
    let store = SessionStore::connect(db.path().to_str().unwrap())
        .await
        .unwrap();
    let inner = &store.write_queue.as_ref().unwrap().0.0;
    let wal_path = db.path().with_extension("db-wal");

    // Start from a warm pool, as in a running daemon. Include cold projection
    // folds, full session replays, transcript pages and blob reads.
    let mut readers = Vec::new();
    for _ in 0..store.read_pool.options().get_max_connections() {
        readers.push(store.read_pool.acquire().await.unwrap());
    }
    for reader in &mut readers {
        reader.return_to_pool().await;
    }

    let mut bounds = Vec::new();
    for sample in 0..SAMPLES {
        let before = crate::bench::read_pool_acquire_histogram();
        crate::bench::set_read_pool_timing(true);

        let clients = futures::future::join_all((0..CLIENTS).map(|lane| {
            let reader = store.clone();
            let sessions = Arc::clone(&sessions);
            tokio::spawn(async move {
                for i in (lane..sessions.len()).step_by(CLIENTS) {
                    let session = sessions[i];
                    assert_eq!(reader.replay_page(session, 0, 32).await.unwrap().len(), 32);
                    assert!(
                        reader
                            .file_blob(session, "missing")
                            .await
                            .unwrap()
                            .is_none()
                    );
                    if i % 20 == 0 {
                        assert!(reader.replay_tree(session).await.unwrap().len() >= 1_001);
                        assert_eq!(
                            reader
                                .project_file_changes(project, 100, 50, None)
                                .await
                                .unwrap()
                                .len(),
                            50
                        );
                    } else if i % 20 == sample + 1 {
                        // Each sample folds a fresh subset of the sessions.
                        reader.read_projection(session).await.unwrap();
                    }
                }
            })
        }));
        let checkpoint = async {
            store
                .put_file_blob(
                    sessions[0],
                    &format!("sample-{sample}"),
                    &vec![0u8; 256 * 1024],
                )
                .await
                .unwrap();
            let _writer = store.writer_pool.acquire().await.unwrap();
            let bytes_before = std::fs::metadata(&wal_path).unwrap().len();
            assert!(bytes_before > 0);
            let started = Instant::now();
            inner.wal.prepare_write(true).await.unwrap();
            assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), 0);
            (bytes_before, started.elapsed())
        };
        let (clients, (wal_bytes, checkpoint_time)) = tokio::join!(clients, checkpoint);
        for client in clients {
            client.unwrap();
        }
        crate::bench::set_read_pool_timing(false);

        let after = crate::bench::read_pool_acquire_histogram();
        let samples: u64 = after.iter().zip(before).map(|(a, b)| a - b).sum();
        assert_eq!(
            samples, 2_150,
            "expected every residual read to acquire once"
        );
        let mut cumulative = 0;
        let p99_bucket = after
            .iter()
            .zip(before)
            .position(|(a, b)| {
                cumulative += a - b;
                cumulative >= (samples * 99).div_ceil(100)
            })
            .unwrap();
        println!(
            "read_pool sample={sample} connections={} clients={CLIENTS} acquisitions={samples} p99_bucket={p99_bucket} at_least_1ms={} wal_bytes_before={wal_bytes} wal_bytes_after=0 truncate_us={}",
            store.read_pool.options().get_max_connections(),
            after[100] - before[100],
            checkpoint_time.as_micros(),
        );
        bounds.push(p99_bucket);
    }
    assert!(
        bounds.iter().all(|&bucket| bucket < 100),
        "p99 >= 1 ms: {bounds:?}"
    );
}

#[tokio::test]
#[ignore = "serial release baseline"]
async fn read_in_code_project_changes() {
    for sample in 0..SAMPLES {
        let (_db, store) = Db::open().await;
        let project = ProjectId::new();
        // Install tracing only after latency sampling, then run the same store calls.
        let mut readers = Vec::new();
        for _ in 0..store.read_pool.options().get_max_connections() {
            readers.push(store.read_pool.acquire().await.unwrap());
        }
        drop(readers);
        let mut sessions = 0;
        for size in [100, 500, 1000] {
            let mut batch = Vec::new();
            for index in sessions..size {
                let session = SessionId::new();
                let message = MessageId::new();
                let part = PartId::new();
                batch.extend(
                    [
                        created(session, Some(project)),
                        started(session, message),
                        Event::TextStart {
                            session,
                            message,
                            part,
                        },
                    ]
                    .into_iter()
                    .map(|event| (session, event)),
                );
                for event in 0..28 {
                    batch.push((session, delta(session, message, part, 32)));
                    if event % 7 == 0 {
                        batch.push((
                            session,
                            Event::FilesChanged {
                                session,
                                message,
                                call: None,
                                files: vec![hya_native_v3_wire::domain::revert::FileChange {
                                    path: format!("/bench/{index}/{event}"),
                                    before: hya_native_v3_wire::domain::revert::FileState::Absent,
                                    observed: false,
                                }],
                            },
                        ));
                    }
                }
            }
            store.append_events_batch(batch).await.unwrap();
            sessions = size;
            let mut list_us = 0.;
            let mut files_us = 0.;
            for iteration in 0..21 {
                let t = Instant::now();
                let list = store
                    .project_session_changes(project, 0, 200, None)
                    .await
                    .unwrap();
                let list_elapsed = t.elapsed();
                let t = Instant::now();
                let files = store
                    .project_file_changes(project, 0, 200, None)
                    .await
                    .unwrap();
                let files_elapsed = t.elapsed();
                if iteration > 0 {
                    list_us += list_elapsed.as_secs_f64() * 1e6;
                    files_us += files_elapsed.as_secs_f64() * 1e6;
                }
                assert_eq!(list.len(), size.min(200));
                assert_eq!(files.len(), 200);
            }
            let mut readers = Vec::new();
            for _ in 0..store.read_pool.options().get_max_connections() {
                let mut conn = store.read_pool.acquire().await.unwrap();
                sqlx::Connection::clear_cached_statements(&mut *conn)
                    .await
                    .unwrap();
                {
                    let mut handle = conn.lock_handle().await.unwrap();
                    // Capture the statement actually executed, with its bound values.
                    unsafe {
                        libsqlite3_sys::sqlite3_trace_v2(
                            handle.as_raw_handle().as_ptr(),
                            libsqlite3_sys::SQLITE_TRACE_PROFILE as u32,
                            Some(capture_query_work),
                            std::ptr::null_mut(),
                        );
                    }
                }
                readers.push(conn);
            }
            drop(readers);
            *QUERY_WORK.lock().unwrap() = Some(Vec::new());
            let list = store
                .project_session_changes(project, 0, 200, None)
                .await
                .unwrap();
            let files = store
                .project_file_changes(project, 0, 200, None)
                .await
                .unwrap();
            let observed = QUERY_WORK.lock().unwrap().take().unwrap();
            let [list_stats, file_stats] = observed.as_slice() else {
                panic!("expected exactly two profiled statements");
            };
            for (kind, stats) in [("list", list_stats), ("files", file_stats)] {
                let query = format!("EXPLAIN QUERY PLAN {}", stats.query);
                let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&query)
                    .fetch_all(&store.read_pool)
                    .await
                    .unwrap();
                if sample == 0 {
                    println!("project_{kind}_plan sessions={size} {plan:?}");
                }
            }
            let mut readers = Vec::new();
            for _ in 0..store.read_pool.options().get_max_connections() {
                let mut conn = store.read_pool.acquire().await.unwrap();
                {
                    let mut handle = conn.lock_handle().await.unwrap();
                    unsafe {
                        libsqlite3_sys::sqlite3_trace_v2(
                            handle.as_raw_handle().as_ptr(),
                            0,
                            None,
                            std::ptr::null_mut(),
                        );
                    }
                }
                readers.push(conn);
            }
            println!(
                "project sample={sample} sessions={size} list_rows={} file_rows={} list_vm_steps={} file_vm_steps={} list_fullscan_steps={} file_fullscan_steps={} list_sorts={} file_sorts={} list_us={:.3} files_us={:.3}",
                list.len(),
                files.len(),
                list_stats.vm_steps,
                file_stats.vm_steps,
                list_stats.fullscan_steps,
                file_stats.fullscan_steps,
                list_stats.sorts,
                file_stats.sorts,
                list_us / 20.,
                files_us / 20.,
            );
        }
        store.writer_pool.close().await;
    }
}

#[tokio::test]
#[ignore = "serial release baseline"]
async fn read_in_code_degraded_memory() {
    for sample in 0..SAMPLES {
        for count in [10_000, 50_000] {
            for waiting in [false, true] {
                let (_db, store) = Db::open().await;
                // Prevent writer progress, while preserving the normal enqueue
                // path and (in the waiting case) its pending oneshot.
                let queue = store.write_queue.as_ref().unwrap();
                let mut tx = store
                    .writer_pool
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .unwrap();
                black_box(&mut tx);
                if !waiting {
                    queue.0.0.state().degraded = Some("baseline stall".to_owned());
                }
                let session = SessionId::new();
                let event = delta(session, MessageId::new(), PartId::new(), 128);
                let mut tasks = Vec::with_capacity(count);
                ALLOCATED.set(Some((0, 0)));
                for _ in 0..count {
                    if waiting {
                        let store = store.clone();
                        let event = event.clone();
                        tasks.push(tokio::spawn(async move {
                            store.append_event(session, &event).await
                        }));
                    } else {
                        store.append_event(session, &event).await.unwrap();
                    }
                }
                while queue.0.0.state().queue.len() < count {
                    tokio::task::yield_now().await;
                }
                let net = ALLOCATED.take().unwrap().0;
                {
                    let mut state = queue.0.0.state();
                    assert_eq!(state.queue.len(), count);
                    assert!(
                        state
                            .queue
                            .iter()
                            .all(|entry| entry.waiter.is_some() == waiting)
                    );
                    state.queue.clear();
                }
                println!(
                    "memory sample={sample} ops={count} waiting={waiting} allocated_bytes_per_op={:.3}",
                    net as f64 / count as f64
                );
                for task in &tasks {
                    task.abort();
                }
                for task in tasks {
                    assert!(task.await.is_err());
                }
                tx.rollback().await.unwrap();
                store.writer_pool.close().await;
            }
        }
    }
}

#[tokio::test]
#[ignore = "serial release baseline"]
async fn read_in_code_writer_fanout() {
    use crate::{ClaimRequest, GuardedAppend};
    for sample in 0..SAMPLES {
        for concurrency in [1, 8, 32, 1000] {
            for mixed in [false, true] {
                let (_db, store) = Db::open().await;
                let mut sessions = Vec::new();
                for _ in 0..concurrency {
                    let session = SessionId::new();
                    let message = MessageId::new();
                    let mut history = vec![created(session, None), started(session, message)];
                    let results: Vec<_> = (0..72)
                        .map(|_| {
                            let part = PartId::new();
                            let call = ToolCallId::new();
                            history.push(Event::ToolCallRequested {
                                session,
                                message,
                                part,
                                call,
                                name: "read".into(),
                                input: serde_json::json!({"path": "/bench/source"}),
                                provider_data: None,
                            });
                            Event::ToolResult {
                                session,
                                message,
                                part,
                                call,
                                output: serde_json::json!({"text": "x".repeat(256)}),
                                time_ms: 1,
                                authorization: None,
                            }
                        })
                        .collect();
                    store.append_events(session, history).await.unwrap();
                    let claim = store
                        .acquire_bundle_claim("bench", &session.to_string(), "writer", None, None)
                        .await
                        .unwrap();
                    let projection = store.read_projection_shared(session).await.unwrap();
                    let signature = store.projections.reducers().signature();
                    let snapshot = projection.encode_snapshot_with(&signature).unwrap();
                    sessions.push((session, results, claim, projection.last_seq, snapshot));
                }
                let before = store.write_queue_metrics().unwrap();
                let t = Instant::now();
                let store_ref = &store;
                let results = futures::future::join_all(sessions.into_iter().map(
                    |(session, results, claim, seq, snapshot)| async move {
                        let store = store_ref;
                        let bytes = [0; 4096];
                        let mut latency = Vec::new();
                        let child = SessionId::new();
                        let mut batch_claim = None;
                        for (round, event) in results[..64].iter().enumerate() {
                            let start = Instant::now();
                            let (appended, _) = store.append_event(session, event).await.unwrap();
                            latency.push(start.elapsed().as_secs_f64() * 1e3);
                            if mixed && matches!(round, 0 | 32) {
                                // Model a child placement and its later release. Both touch the
                                // parent log and the child log with the same writer reservation.
                                let parent_event = Event::Extension {
                                    session,
                                    bundle: "bench".into(),
                                    kind: "placement".into(),
                                    payload: serde_json::json!({"child": child}),
                                };
                                let (child_event, acquire) = if round == 0 {
                                    (
                                        Event::SessionCreated {
                                            session: child,
                                            parent: Some(session),
                                            agent: "build".into(),
                                            model: "fake".into(),
                                            workdir: ".".into(),
                                            project: None,
                                            kind: SessionKind::Project,
                                        },
                                        vec![ClaimRequest {
                                            bundle: "bench/placement".into(),
                                            claim_key: child.to_string(),
                                            owner: "writer".into(),
                                            ttl_ms: None,
                                            metadata: serde_json::Value::Null,
                                        }],
                                    )
                                } else {
                                    (
                                        Event::Extension {
                                            session: child,
                                            bundle: "bench".into(),
                                            kind: "finished".into(),
                                            payload: serde_json::Value::Null,
                                        },
                                        Vec::new(),
                                    )
                                };
                                let (_, acquired) = store
                                    .append_guarded(GuardedAppend {
                                        fence: Some(claim.clone()),
                                        expect: vec![(session, appended)],
                                        events: vec![(session, parent_event), (child, child_event)],
                                        acquire,
                                        release: batch_claim.take().into_iter().collect(),
                                        ..GuardedAppend::default()
                                    })
                                    .await
                                    .unwrap();
                                batch_claim = acquired.into_iter().next();
                                let version = u64::from(round != 0);
                                let entry = store
                                    .put_scoped_bundle_state(
                                        "bench",
                                        "placement",
                                        &session.to_string(),
                                        b"value",
                                        Some(version),
                                    )
                                    .await
                                    .unwrap();
                                assert_eq!(entry.version, version + 1);
                                if round == 32 {
                                    store.renew_bundle_claim(&claim, None, None).await.unwrap();
                                }
                            }
                            if mixed && round % 8 == 0 {
                                store
                                    .append_guarded(GuardedAppend {
                                        fence: Some(claim.clone()),
                                        events: vec![(session, results[64 + round / 8].clone())],
                                        blobs: vec![(
                                            session,
                                            format!("{round:064x}"),
                                            bytes.to_vec(),
                                        )],
                                        ..GuardedAppend::default()
                                    })
                                    .await
                                    .unwrap();
                            }
                            if mixed && round == 32 {
                                store
                                    .write_queue
                                    .as_ref()
                                    .unwrap()
                                    .submit_durable(
                                        DurableWrite::Snapshot {
                                            session,
                                            seq,
                                            reducers_epoch: 0,
                                            payload: snapshot.clone(),
                                        },
                                        snapshot.len(),
                                        Vec::new(),
                                        Vec::new(),
                                    )
                                    .await
                                    .unwrap();
                            }
                        }
                        if mixed {
                            store.release_bundle_claim(&claim).await.unwrap();
                        }
                        latency
                    },
                ))
                .await;
                let wall = t.elapsed().as_secs_f64();
                let mut latencies = Vec::new();
                latencies.extend(results.into_iter().flatten());
                latencies.sort_by(f64::total_cmp);
                let after = store.write_queue_metrics().unwrap();
                let writer = after.writer_time - before.writer_time;
                let auxiliary = after.auxiliary_time - before.auxiliary_time;
                let raw = after.raw_tx_requests - before.raw_tx_requests;
                assert_eq!(raw, 0);
                assert_eq!(after.raw_tx_wait - before.raw_tx_wait, Duration::ZERO);
                assert_eq!(
                    after.durable_ops - before.durable_ops,
                    if mixed { concurrency as u64 * 15 } else { 0 }
                );
                assert_eq!(
                    after.snapshot_upserts - before.snapshot_upserts,
                    if mixed { concurrency as u64 } else { 0 }
                );
                assert!(matches!(store.health(), StoreHealth::Healthy));
                let breakdown = [
                    ("fence", after.fence_time - before.fence_time),
                    (
                        "append_batch",
                        after.batch_guard_time - before.batch_guard_time,
                    ),
                    ("blob", after.guarded_blob_time - before.guarded_blob_time),
                    ("snapshot", after.snapshot_time - before.snapshot_time),
                    ("cas", after.bundle_state_time - before.bundle_state_time),
                    ("claim", after.bundle_claim_time - before.bundle_claim_time),
                ];
                assert_eq!(
                    breakdown.iter().map(|(_, time)| *time).sum::<Duration>(),
                    auxiliary
                );
                let detail = breakdown
                    .iter()
                    .map(|(name, time)| format!("{name}_ms={:.6}", time.as_secs_f64() * 1e3))
                    .collect::<Vec<_>>()
                    .join(" ");
                println!(
                    "fanout sample={sample} sessions={concurrency} mixed={mixed} append_per_s={:.3} append_p50_ms={:.6} append_p99_ms={:.6} groups={} raw_barriers={raw} writer_ms={:.6} auxiliary_ms={:.6} auxiliary_pct={:.4} guarded_total_ms={:.6} {detail}",
                    latencies.len() as f64 / wall,
                    percentile(&latencies, 0.5),
                    percentile(&latencies, 0.99),
                    after.writer_groups - before.writer_groups,
                    writer.as_secs_f64() * 1e3,
                    auxiliary.as_secs_f64() * 1e3,
                    100.0 * auxiliary.as_secs_f64() / writer.as_secs_f64(),
                    (after.guarded_time - before.guarded_time).as_secs_f64() * 1e3,
                );
                store.writer_pool.close().await;
            }
        }
    }
}

#[test]
fn projection_estimator_matches_heap_through_growth_and_pruning() {
    use crate::projection_size;
    use hya_native_v3_wire::domain::{
        ProjectionReducer, ProjectionReducerRegistry, TodoItem, TodoStatus,
    };
    use serde_json::{Value, json};

    struct Prune;
    impl ProjectionReducer for Prune {
        fn bundle_id(&self) -> &str {
            "test/prune"
        }

        fn fold_extension(
            &self,
            projection: &mut Projection,
            _: SessionId,
            _: &str,
            payload: &Value,
        ) {
            crate::measure_projection_reducer(projection, |projection, heap| {
                heap.update_bundle(projection, self.bundle_id(), |entry| {
                    *entry.or_insert(Value::Null) = payload.clone();
                });
            });
        }
    }

    let session = SessionId::new();
    let reducers = ProjectionReducerRegistry::new().with_reducer(Arc::new(Prune));
    ALLOCATED.set(Some((0, 0)));
    let mut projection = Arc::new(Projection::default());
    let mut actual = ALLOCATED.take().unwrap().0;
    let mut estimate = projection_size::projection_bytes(&projection);
    let mut seq = 0;
    let mut max_error = 0_f64;
    let mut fold = |event| {
        seq += 1;
        let envelope = Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event,
        };
        ALLOCATED.set(Some((0, 0)));
        projection_size::apply(
            Arc::get_mut(&mut projection).unwrap(),
            &mut estimate,
            &envelope,
            &reducers,
        );
        actual += ALLOCATED.take().unwrap().0;
        assert_eq!(
            estimate,
            projection_size::projection_bytes(&projection),
            "drift at seq {seq}"
        );
        let error = (estimate as f64 - actual as f64).abs() / actual as f64;
        assert!(
            error <= 0.2,
            "seq {seq}: estimated={estimate} allocated={actual} error={error:.4}"
        );
        max_error = max_error.max(error);
        (estimate, actual)
    };

    let mut messages = Vec::new();
    let mut growth = (0, 0);
    for index in 0..48 {
        let message = MessageId::new();
        let part = PartId::new();
        messages.push((message, part));
        fold(Event::MessageStarted {
            session,
            message,
            role: Role::Assistant,
            agent: Some("build".into()),
            model: Some("fake/model".into()),
        });
        fold(Event::TextStart {
            session,
            message,
            part,
        });
        growth = fold(Event::TextDelta {
            session,
            message,
            part,
            delta: "x".repeat(2_153 + index * 32),
        });
    }
    fold(Event::TodosUpdated {
        session,
        todos: (0..20)
            .map(|index| TodoItem {
                id: format!("todo-{index}"),
                content: "follow up ".repeat(180),
                status: TodoStatus::Pending,
            })
            .collect(),
    });
    fold(Event::Extension {
        session,
        bundle: "test/prune".into(),
        kind: "grow".into(),
        payload: json!(
            (0..80)
                .map(|_| json!({"text": "a".repeat(900)}))
                .collect::<Vec<_>>()
        ),
    });
    for _ in 0..20 {
        fold(Event::Extension {
            session,
            bundle: "test/raw".into(),
            kind: "grow".into(),
            payload: json!({"text": "b".repeat(500)}),
        });
    }
    let (message, part) = messages[0];
    fold(Event::TextReplace {
        session,
        message,
        part,
        text: "replacement".into(),
    });
    let (message, part) = messages[1];
    fold(Event::PartDeleted {
        session,
        message,
        part,
    });
    let (message, _) = messages[5];
    let reverted = fold(Event::SessionReverted {
        session,
        message,
        files: vec![],
    });
    fold(Event::SessionUnreverted {
        session,
        files: vec![],
    });
    fold(Event::SessionReverted {
        session,
        message,
        files: vec![],
    });
    fold(Event::MessageStarted {
        session,
        message: MessageId::new(),
        role: Role::User,
        agent: None,
        model: None,
    });
    fold(Event::TodosUpdated {
        session,
        todos: vec![],
    });
    let shrunk = fold(Event::Extension {
        session,
        bundle: "test/prune".into(),
        kind: "prune".into(),
        payload: json!([]),
    });
    println!(
        "projection estimate/allocated bytes: grow={growth:?} reverted={reverted:?} shrink={shrunk:?} max_error={:.4}% drift_bytes=0",
        max_error * 100.0
    );
}

#[test]
fn projection_estimator_cleared_ordered_map_releases_capacity() {
    use hya_native_v3_wire::domain::{ProjectionReducer, ProjectionReducerRegistry};
    use serde_json::{Map, Value};

    struct State;
    impl ProjectionReducer for State {
        fn bundle_id(&self) -> &str {
            "test/object"
        }

        fn fold_extension(&self, projection: &mut Projection, _: SessionId, kind: &str, _: &Value) {
            crate::measure_projection_reducer(projection, |projection, heap| {
                heap.update_bundle(projection, self.bundle_id(), |entry| {
                    let fields = entry
                        .or_insert_with(|| Value::Object(Map::new()))
                        .as_object_mut()
                        .unwrap();
                    if kind == "clear" {
                        fields.clear();
                    } else {
                        for index in 0..20_000 {
                            fields.insert(index.to_string(), Value::Bool(true));
                        }
                    }
                });
            });
        }
    }

    let session = SessionId::new();
    let reducers = ProjectionReducerRegistry::new().with_reducer(Arc::new(State));
    ALLOCATED.set(Some((0, 0)));
    let mut projection = Arc::new(Projection::default());
    let mut actual = ALLOCATED.take().unwrap().0;
    let mut estimate = crate::projection_size::projection_bytes(&projection);
    for (index, kind) in ["grow", "clear"].into_iter().enumerate() {
        let envelope = Envelope {
            seq: EventSeq(index as u64 + 1),
            ts_millis: 0,
            event: Event::Extension {
                session,
                bundle: "test/object".into(),
                kind: kind.into(),
                payload: Value::Null,
            },
        };
        ALLOCATED.set(Some((0, 0)));
        crate::projection_size::apply(
            Arc::get_mut(&mut projection).unwrap(),
            &mut estimate,
            &envelope,
            &reducers,
        );
        actual += ALLOCATED.take().unwrap().0;
        let error = (estimate as f64 - actual as f64).abs() / actual as f64;
        println!(
            "ordered map {kind}: estimated={estimate} allocated={actual} error={:.4}%",
            error * 100.0
        );
        assert!(error < 0.15);
        assert_eq!(
            estimate,
            crate::projection_size::projection_bytes(&projection)
        );
    }
    assert!(actual < 2_000, "clear retained {actual} bytes");
}
