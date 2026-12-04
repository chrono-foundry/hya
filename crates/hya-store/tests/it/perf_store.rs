//! SQLite writer and projection-cache experiments (E2/E3). Run with `--ignored --nocapture`; env:
//! `PERF_DIR` scratch dir, `PERF_C` concurrency list, `PERF_SECS`, `PERF_REPS`,
//! `PERF_RATE` offered events/s, `PERF_SRC` dir of source `db*.db`, `PERF_S` session counts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hya_native_v3_wire::domain::bench::phase;
use hya_native_v3_wire::domain::{
    AgentName, Event, FinishReason, MessageId, ModelRef, PartId, Role, SessionId, SessionKind,
};
use hya_store::{SessionStore, StoreHealth};

fn env_list(name: &str, default: &str) -> Vec<usize> {
    std::env::var(name)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .map(|v| v.trim().parse().unwrap())
        .collect()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let parent = std::env::var_os("PERF_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = parent.join(format!("hya-perf-store-{}", SessionId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rss_mb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        / 1024
}

fn tick(session: SessionId, i: u64) -> Event {
    Event::Extension {
        session,
        bundle: "perf".into(),
        kind: "tick".into(),
        payload: serde_json::json!({ "i": i, "pad": "x".repeat(100) }),
    }
}

async fn fresh_store(path: &std::path::Path, sessions: usize) -> (SessionStore, Vec<SessionId>) {
    let store = SessionStore::connect(path.to_str().unwrap()).await.unwrap();
    let mut ids = Vec::with_capacity(sessions);
    for _ in 0..sessions {
        let session = SessionId::new();
        store
            .append_events(
                session,
                vec![Event::SessionCreated {
                    session,
                    parent: None,
                    agent: AgentName::new("bench"),
                    model: ModelRef::new("fake/model"),
                    workdir: "/tmp".into(),
                    project: None,
                    kind: SessionKind::Project,
                }],
            )
            .await
            .unwrap();
        // Active sessions are cached, so commits pay the cache apply.
        store.read_projection_shared(session).await.unwrap();
        ids.push(session);
    }
    (store, ids)
}

fn phase_delta(before: &[(u64, u64); 13], after: &[(u64, u64); 13]) -> String {
    phase::NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| after[*i].0 > before[*i].0)
        .map(|(i, name)| {
            let calls = after[i].0 - before[i].0;
            let ns = after[i].1 - before[i].1;
            format!(
                "{name}={calls}/{:.1}us_each",
                ns as f64 / calls as f64 / 1e3
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// E2a: closed loop, C sessions each appending single-event submissions back to back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf-verify harness"]
async fn perf_writer_closed() {
    let dir = Scratch::new();
    let secs = env_list("PERF_SECS", "5")[0] as u64;
    let reps = env_list("PERF_REPS", "1")[0];
    phase::set_enabled(true);
    hya_store::bench::set_commit_timing(true);
    for c in env_list("PERF_C", "1,32,1000") {
        for rep in 0..reps {
            let (store, ids) = fresh_store(&dir.0.join(format!("e2-{c}-{rep}.db")), c).await;
            let p0 = phase::snapshot();
            let commits_before = hya_store::bench::commit_timing();
            let deadline = Instant::now() + Duration::from_secs(secs);
            let started = Instant::now();
            let tasks = ids
                .into_iter()
                .map(|session| {
                    let store = store.clone();
                    tokio::spawn(async move {
                        let mut lat = Vec::new();
                        let mut i = 0;
                        while Instant::now() < deadline {
                            let t = Instant::now();
                            store
                                .append_event(session, &tick(session, i))
                                .await
                                .unwrap();
                            lat.push(t.elapsed().as_micros() as u64);
                            i += 1;
                        }
                        lat
                    })
                })
                .collect::<Vec<_>>();
            let mut lat = Vec::new();
            for task in tasks {
                lat.extend(task.await.unwrap());
            }
            let elapsed = started.elapsed().as_secs_f64();
            let commits_after = hya_store::bench::commit_timing();
            let commits = commits_after.commits - commits_before.commits;
            let slow_commits = commits_after.slow_commits - commits_before.slow_commits;
            let commit_ns = commits_after.nanos - commits_before.nanos;
            let slow_commit_ns = commits_after.slow_nanos - commits_before.slow_nanos;
            assert!(
                commits > 0 && commit_ns > 0,
                "missing SQLite COMMIT timings"
            );
            let writer_commit_slow_time_share = slow_commit_ns as f64 / commit_ns as f64;
            lat.sort_unstable();
            let pct = |f: f64| lat[((lat.len() as f64 * f) as usize).min(lat.len() - 1)];
            let degraded = !matches!(store.health(), StoreHealth::Healthy);
            // Tail share: submits over 1 ms and their share of summed latency (checkpoint stalls at c=1).
            let slow = lat.iter().filter(|l| **l > 1000).count();
            let slow_share = lat.iter().filter(|l| **l > 1000).sum::<u64>() as f64
                / lat.iter().sum::<u64>() as f64;
            println!(
                "E2a c={c} rep={rep} slow_over_1ms={slow} slow_time_share={slow_share:.2} writer_commits={commits} writer_commits_over_1ms={slow_commits} writer_commit_ns={commit_ns} writer_commit_over_1ms_ns={slow_commit_ns} writer_commit_slow_time_share={writer_commit_slow_time_share:.6} events={} events_per_s={:.0} lat_us_p50={} p99={} max={} degraded={degraded} rss_mb={} {}",
                lat.len(),
                lat.len() as f64 / elapsed,
                pct(0.5),
                pct(0.99),
                lat.last().unwrap(),
                rss_mb(),
                phase_delta(&p0, &phase::snapshot()),
            );
        }
    }
    hya_store::bench::set_commit_timing(false);
}

/// E2b: open loop at `PERF_RATE` events/s across 1,000 sessions: queue depth,
/// memory, and when the RAM-acknowledge (degraded) path engages.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf-verify harness"]
async fn perf_writer_overload() {
    let dir = Scratch::new();
    let secs = env_list("PERF_SECS", "10")[0] as u64;
    let rate = env_list("PERF_RATE", "50000")[0] as u64;
    let _bench = hya_store::bench::enable();
    phase::set_enabled(true);
    let (store, ids) = fresh_store(&dir.0.join("e2b.db"), 1000).await;
    hya_store::bench::warm(&store).await.unwrap();
    let committed0 = hya_store::bench::snapshot().events;
    let submitted = Arc::new(AtomicU64::new(0));
    let acked = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let producer = {
        let (store, submitted, acked) = (store.clone(), submitted.clone(), acked.clone());
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(1));
            let mut i = 0_u64;
            while started.elapsed() < Duration::from_secs(secs) && rss_mb() < 4096 {
                interval.tick().await;
                let due = rate * started.elapsed().as_micros() as u64 / 1_000_000;
                while i < due {
                    let session = ids[(i % ids.len() as u64) as usize];
                    let (store, acked) = (store.clone(), acked.clone());
                    let event = tick(session, i);
                    tokio::spawn(async move {
                        store.append_event(session, &event).await.unwrap();
                        acked.fetch_add(1, Ordering::Relaxed);
                    });
                    i += 1;
                    submitted.store(i, Ordering::Relaxed);
                }
            }
        })
    };
    let mut degraded_at = None;
    let drained_at;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let t = started.elapsed().as_secs_f64();
        let producer_done = producer.is_finished();
        let committed = hya_store::bench::snapshot().events - committed0;
        let sub = submitted.load(Ordering::Relaxed);
        let degraded = !matches!(store.health(), StoreHealth::Healthy);
        if degraded && degraded_at.is_none() {
            degraded_at = Some(t);
        }
        println!(
            "E2b t={t:.1} submitted={sub} acked={} committed={committed} queue_depth={} rss_mb={} degraded={degraded}",
            acked.load(Ordering::Relaxed),
            sub.saturating_sub(committed),
            rss_mb(),
        );
        if producer_done && acked.load(Ordering::Relaxed) >= sub && committed >= sub {
            drained_at = t;
            break;
        }
        assert!(t <= secs as f64 + 60.0, "writer did not drain");
    }
    producer.await.unwrap();
    println!(
        "E2b summary rate={rate} secs={secs} degraded_at_s={degraded_at:?} drained_at_s={drained_at:.1} {}",
        phase_delta(&[(0, 0); 13], &phase::snapshot())
    );
}

async fn source_logs(src: &std::path::Path) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut files = std::fs::read_dir(src)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "db"))
        .collect::<Vec<_>>();
    files.sort();
    for file in files {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=ro", file.display()))
            .await
            .unwrap();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT CAST(session_id AS TEXT), payload FROM event_log ORDER BY seq")
                .fetch_all(&pool)
                .await
                .unwrap();
        pool.close().await;
        let key = rows[0].0.clone();
        out.push((key, rows.into_iter().map(|(_, p)| p).collect()));
    }
    out
}

/// 501 events per session, including 300 assistant text deltas.
fn synthetic_log(session: SessionId) -> Vec<Event> {
    let agent = AgentName::new("bench");
    let model = ModelRef::new("fake/model");
    let mut events = vec![Event::SessionCreated {
        session,
        parent: None,
        agent: agent.clone(),
        model: model.clone(),
        workdir: ".".into(),
        project: None,
        kind: SessionKind::Project,
    }];
    for turn in 0..20 {
        let user: MessageId = format!("00000000-0000-4000-8000-{:012x}", turn * 2)
            .parse()
            .unwrap();
        let message: MessageId = format!("00000000-0000-4000-8000-{:012x}", turn * 2 + 1)
            .parse()
            .unwrap();
        let part: PartId = format!("00000000-0000-4000-8001-{turn:012x}")
            .parse()
            .unwrap();
        let prompt: PartId = format!("00000000-0000-4000-8002-{turn:012x}")
            .parse()
            .unwrap();
        events.extend([
            Event::MessageStarted {
                session,
                message: user,
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message: user,
                part: prompt,
            },
            Event::TextDelta {
                session,
                message: user,
                part: prompt,
                delta: format!("Review module {turn} and explain its resource lifecycle."),
            },
            Event::MessageFinished {
                session,
                message: user,
                role: Role::User,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
            Event::MessageStarted {
                session,
                message,
                role: Role::Assistant,
                agent: Some(agent.clone()),
                model: Some(model.clone()),
            },
            Event::StepStarted {
                session,
                message,
                step: 0,
                view: None,
            },
            Event::TextStart {
                session,
                message,
                part,
            },
        ]);
        for chunk in 0..15 {
            let delta = format!("Module {turn}, section {chunk}:\n")
                + &"The caller opens a connection before reading the index. The handle is released when iteration completes.\n".repeat(16);
            events.push(Event::TextDelta {
                session,
                message,
                part,
                delta,
            });
        }
        events.extend([
            Event::TextEnd {
                session,
                message,
                part,
            },
            Event::StepFinished {
                session,
                message,
                step: 0,
                finish: FinishReason::Stop,
                error: None,
            },
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ]);
    }
    events
}

/// E3: round-robin projection reads over S realistic sessions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf-verify harness"]
async fn perf_projection_cache() {
    let dir = Scratch::new();
    let db = dir.0.join("e3.db");
    let sizes = env_list("PERF_S", "128,256,512,1000");
    let max_sessions = *sizes.iter().max().unwrap();
    let logs = match std::env::var_os("PERF_SRC") {
        Some(src) => {
            let logs = source_logs(&PathBuf::from(src)).await;
            assert!(!logs.is_empty(), "PERF_SRC contains no SQLite logs");
            Some(logs)
        }
        None => None,
    };
    let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
    let mut ids = Vec::with_capacity(max_sessions);
    for k in 0..max_sessions {
        let session = if logs.is_some() {
            SessionId::new()
        } else {
            format!("hysec_{k:020}").parse().unwrap()
        };
        let events = if let Some(logs) = &logs {
            let (key, payloads) = &logs[k % logs.len()];
            let new_key = session.to_string();
            payloads
                .iter()
                .map(|p| serde_json::from_str::<Event>(&p.replace(key.as_str(), &new_key)).unwrap())
                .collect::<Vec<_>>()
        } else {
            synthetic_log(session)
        };
        if k == 0 && logs.is_none() {
            let bytes: usize = events
                .iter()
                .map(|event| serde_json::to_vec(event).unwrap().len())
                .sum();
            println!(
                "E3 fixture sessions={max_sessions} events_per_session={} payload_bytes_per_session={bytes}",
                events.len()
            );
        }
        store.append_events(session, events).await.unwrap();
        ids.push(session);
    }
    drop(store);
    phase::set_enabled(true);
    let passes = env_list("PERF_PASSES", "3")[0];
    for s in sizes {
        for rep in 0..env_list("PERF_REPS", "1")[0] {
            let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
            // Warm pass (first reads also persist durable snapshots where due).
            for id in &ids[..s] {
                store.read_projection_shared(*id).await.unwrap();
            }
            let c0 = phase::counters();
            let p0 = phase::snapshot();
            let rss0 = rss_mb();
            let started = Instant::now();
            for _ in 0..passes {
                for id in &ids[..s] {
                    store.read_projection_shared(*id).await.unwrap();
                }
            }
            let reads = (s * passes) as f64;
            let elapsed = started.elapsed().as_secs_f64();
            let c = phase::counters();
            let misses = c[phase::CACHE_MISS] - c0[phase::CACHE_MISS];
            let cache_bytes = store.projection_cache_bytes();
            println!(
                "E3 s={s} rep={rep} reads={reads} us_per_read={:.1} misses={misses} miss_rate={:.3} rows_per_read={:.1} row_bytes_per_read={:.0} snapshot_bytes_per_read={:.0} cache_bytes={cache_bytes} rss_mb={}->{} {}",
                elapsed / reads * 1e6,
                misses as f64 / reads,
                (c[phase::ROWS] - c0[phase::ROWS]) as f64 / reads,
                (c[phase::ROW_BYTES] - c0[phase::ROW_BYTES]) as f64 / reads,
                (c[phase::SNAPSHOT_BYTES] - c0[phase::SNAPSHOT_BYTES]) as f64 / reads,
                rss0,
                rss_mb(),
                phase_delta(&p0, &phase::snapshot()),
            );
            assert!(cache_bytes <= hya_store::DEFAULT_PROJECTION_CACHE_BYTES);
            if logs.is_none() && s == 1_000 {
                assert_eq!(
                    misses, 0,
                    "the default budget fits the 1,000-session fixture"
                );
            }
            drop(store);
        }
    }
}
