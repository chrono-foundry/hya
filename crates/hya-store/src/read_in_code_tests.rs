#![allow(clippy::unwrap_used)]

use super::*;
use hya_proto::{MessageId, PartId, ProjectId, Role, SessionKind, ToolCallId};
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
    async fn open() -> (Self, crate::SessionStore) {
        let path = std::env::temp_dir().join(format!("hya-ht04-{}", SessionId::new()));
        std::fs::create_dir(&path).unwrap();
        let store = crate::SessionStore::connect_with_write_timeout(
            path.join("bench.db").to_str().unwrap(),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        (Self(path), store)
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
            || sql.starts_with(b"SELECT session_id, ts, path, before_kind"))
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
                                files: vec![hya_proto::revert::FileChange {
                                    path: format!("/bench/{index}/{event}"),
                                    before: hya_proto::revert::FileState::Absent,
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
                    .list_sessions_in_since(project, 0, 200, None)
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
                .list_sessions_in_since(project, 0, 200, None)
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
    use hya_proto::{ProjectionReducer, ProjectionReducerRegistry, TodoItem, TodoStatus};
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
    use hya_proto::{ProjectionReducer, ProjectionReducerRegistry};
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
