use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use anyhow::{Context as _, bail};
use eventsource_stream::Eventsource as _;
use futures::TryStreamExt as _;
use reqwest::{Client, Response};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Connection as _, SqliteConnection, sqlite::SqliteConnectOptions};
use tokio::time::Instant;

use super::{Args, Shared, Subscribers, backend::Backend, provider::MARKER};

const BUCKETS: usize = 512;
const COMMIT_STALL_WARMUP_SECS: f64 = 5.0;

pub(super) struct Latency {
    buckets: [u64; BUCKETS],
    count: u64,
    max_us: u64,
}

impl Default for Latency {
    fn default() -> Self {
        Self {
            buckets: [0; BUCKETS],
            count: 0,
            max_us: 0,
        }
    }
}

impl Latency {
    pub(super) fn record(&mut self, us: u64) {
        // Sixteen subdivisions per power of two after the first 32 µs.
        let shift = us.max(1).ilog2().saturating_sub(4);
        let index = ((shift as usize * 16) + (us >> shift) as usize).min(BUCKETS - 1);
        self.buckets[index] += 1;
        self.count += 1;
        self.max_us = self.max_us.max(us);
    }

    fn merge(&mut self, other: &Self) {
        for (a, b) in self.buckets.iter_mut().zip(other.buckets) {
            *a += b;
        }
        self.count += other.count;
        self.max_us = self.max_us.max(other.max_us);
    }

    fn summary(&self) -> Value {
        let max_ms = self.max_us as f64 / 1000.0;
        let percentile = |q: f64| {
            if self.count == 0 {
                return None;
            }
            let rank = (self.count as f64 * q).ceil() as u64;
            let mut seen = 0;
            for (index, count) in self.buckets.iter().enumerate() {
                seen += count;
                if seen >= rank {
                    let upper_us = if index < 32 {
                        index as u64
                    } else {
                        (17 + (index % 16) as u64) * (1 << (index / 16 - 1)) - 1
                    };
                    return Some((upper_us as f64 / 1000.0).min(max_ms));
                }
            }
            unreachable!("histogram count equals the sum of its buckets");
        };
        json!({
            "samples": self.count, "p50": percentile(0.50), "p95": percentile(0.95),
            "p99": percentile(0.99), "max": (self.count > 0).then_some(max_ms)
        })
    }
}

#[derive(Default)]
pub(super) struct StreamMetrics {
    pub(super) steps: Latency,
    delta: Latency,
    interval_delta: Latency,
    live_frames: u64,
    live_window: VecDeque<u64>,
    live_window_peak: usize,
}

pub(super) async fn open(client: &Client, url: String) -> anyhow::Result<Response> {
    Ok(client.get(url).send().await?.error_for_status()?)
}

pub(super) async fn receive(response: Response, shared: Arc<Shared>) -> anyhow::Result<()> {
    let mut events = response.bytes_stream().eventsource();
    let mut rotated_windows: HashMap<String, VecDeque<u64>> = HashMap::new();
    while let Some(frame) = events.try_next().await? {
        let received = shared.elapsed_us();
        let frame: Value = serde_json::from_str(&frame.data).context("decode backend SSE frame")?;
        if frame.get("resync").is_some() {
            shared.resyncs.fetch_add(1, Relaxed);
        }
        let event = &frame["event"];
        let Some(text) = event["partAppended"]["textDelta"].as_str() else {
            continue;
        };
        let Some(session) = event["session"].as_str() else {
            continue;
        };
        let Some(index) = shared.sessions.get().and_then(|sessions| {
            sessions
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(session)
                .copied()
        }) else {
            continue;
        };
        if !event["seq"].is_null() && event["seq"] != "0" {
            continue;
        }
        let mut metrics = shared.streams[index]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        metrics.live_frames += 1;
        let window = if shared.load.rotate_sessions {
            rotated_windows.entry(session.to_owned()).or_default()
        } else {
            &mut metrics.live_window
        };
        while window
            .front()
            .is_some_and(|&first| received - first >= 1_000_000)
        {
            window.pop_front();
        }
        window.push_back(received);
        let count = window.len();
        metrics.live_window_peak = metrics.live_window_peak.max(count);
        for marker in text.split(MARKER).skip(1) {
            if let Some((stream, timestamp)) = parse_marker(marker)
                && stream == index
            {
                let latency = received.saturating_sub(timestamp);
                metrics.delta.record(latency);
                metrics.interval_delta.record(latency);
            }
        }
    }
    bail!("backend SSE closed before load finished")
}

fn parse_marker(marker: &str) -> Option<(usize, u64)> {
    let (index, tail) = marker.split_once(':')?;
    let (stamp, _) = tail.split_once('~')?;
    Some((index.parse().ok()?, stamp.parse().ok()?))
}

#[derive(Serialize)]
struct Sample {
    seconds: f64,
    rss_mib: f64,
    rss_high_water_mib: f64,
    rss_anon_mib: f64,
    rss_file_mib: f64,
    rss_shmem_mib: f64,
    user_cores: f64,
    system_cores: f64,
    committed_events: Option<u64>,
    wal_bytes: u64,
    provider_in_flight: usize,
    admitted_turns: usize,
    resyncs: u64,
    emitted_delta_frames: u64,
    emitted_logical_tokens: u64,
    interval_text_latency_ms: Option<Value>,
    open_fds: Option<usize>,
    inotify_instances: Option<usize>,
}

pub(super) struct Observer {
    proc: PathBuf,
    wal: PathBuf,
    conn: SqliteConnection,
    clock_hz: f64,
    previous_ticks: (u64, u64),
    event_start: u64,
    previous_time: Instant,
    samples: Vec<Sample>,
    backend_pid: u32,
    observe_resources: bool,
}

impl Observer {
    pub(super) async fn new(backend: &Backend, observe_resources: bool) -> anyhow::Result<Self> {
        let proc = PathBuf::from(format!("/proc/{}", backend.pid()));
        let previous_ticks = cpu_ticks(&proc)?;
        // SAFETY: sysconf takes a numeric selector and does not access user pointers.
        let clock_hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        anyhow::ensure!(clock_hz > 0, "cannot read Linux clock tick frequency");
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&backend.db)
                .read_only(true)
                .busy_timeout(Duration::from_millis(50)),
        )
        .await?;
        let event_start = event_watermark(&mut conn).await?;
        Ok(Self {
            proc,
            wal: backend.db.with_extension("db-wal"),
            conn,
            clock_hz: clock_hz as f64,
            previous_ticks,
            event_start,
            previous_time: Instant::now(),
            samples: Vec::new(),
            backend_pid: backend.pid(),
            observe_resources,
        })
    }

    pub(super) async fn sample(&mut self, shared: &Shared, start: Instant) -> anyhow::Result<()> {
        let status = fs::read_to_string(self.proc.join("status")).context("read backend memory")?;
        let memory = |key| -> anyhow::Result<f64> {
            let kb: u64 = status
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .and_then(|line| line.split_whitespace().next())
                .context(key)?
                .parse()?;
            Ok(kb as f64 / 1024.0)
        };
        let ticks = cpu_ticks(&self.proc)?;
        let now = Instant::now();
        let wall = (now - self.previous_time).as_secs_f64();
        let wal_bytes = match fs::metadata(&self.wal) {
            Ok(file) => file.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e).context("read SQLite WAL size"),
        };
        let committed_events =
            match tokio::time::timeout(Duration::from_millis(100), event_watermark(&mut self.conn))
                .await
            {
                Ok(Ok(count)) => Some(count - self.event_start),
                Ok(Err(sqlx::Error::Database(error)))
                    if error
                        .code()
                        .is_some_and(|code| matches!(code.as_ref(), "5" | "6")) =>
                {
                    None
                }
                Ok(Err(error)) => return Err(error).context("read committed event watermark"),
                Err(_) => None,
            };
        let (mut open_fds, mut inotify_instances) = (0, 0);
        if self.observe_resources {
            for fd in fs::read_dir(self.proc.join("fd"))? {
                let fd = fd?;
                open_fds += 1;
                match fs::read_link(fd.path()) {
                    Ok(path) => inotify_instances += usize::from(path == *"anon_inode:inotify"),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("inspect backend descriptor"),
                }
            }
        }
        let interval_text_latency_ms = self.observe_resources.then(|| {
            let mut interval_latency = Latency::default();
            for stream in &shared.streams {
                let mut stream = stream
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                interval_latency.merge(&std::mem::take(&mut stream.interval_delta));
            }
            interval_latency.summary()
        });
        self.samples.push(Sample {
            seconds: (now - start).as_secs_f64(),
            rss_mib: memory("VmRSS:")?,
            rss_high_water_mib: memory("VmHWM:")?,
            rss_anon_mib: memory("RssAnon:")?,
            rss_file_mib: memory("RssFile:")?,
            rss_shmem_mib: memory("RssShmem:")?,
            user_cores: (ticks.0 - self.previous_ticks.0) as f64 / (self.clock_hz * wall),
            system_cores: (ticks.1 - self.previous_ticks.1) as f64 / (self.clock_hz * wall),
            committed_events,
            wal_bytes,
            provider_in_flight: shared.activity.active.current.load(Relaxed),
            admitted_turns: shared.activity.admitted.current.load(Relaxed),
            resyncs: shared.resyncs.load(Relaxed),
            emitted_delta_frames: shared.activity.emitted.load(Relaxed),
            emitted_logical_tokens: shared.activity.tokens.load(Relaxed),
            interval_text_latency_ms,
            open_fds: self.observe_resources.then_some(open_fds),
            inotify_instances: self.observe_resources.then_some(inotify_instances),
        });
        self.previous_ticks = ticks;
        self.previous_time = now;
        Ok(())
    }
}

async fn event_watermark(conn: &mut SqliteConnection) -> Result<u64, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'event_log'), 0)",
    )
    .fetch_one(conn)
    .await?;
    Ok(n as u64)
}

fn max_commit_stall_secs(samples: impl Iterator<Item = (f64, Option<u64>, bool)>) -> f64 {
    let mut longest: f64 = 0.0;
    let mut since = None;
    let mut watermark = None;
    for (seconds, count, active) in samples {
        if seconds < COMMIT_STALL_WARMUP_SECS || !active {
            since = None;
            watermark = None;
            continue;
        }
        if count.is_some() && count != watermark {
            watermark = count;
            since = Some(seconds);
        }
        // A busy or timed-out SQLite read does not demonstrate commit progress.
        longest = longest.max(seconds - *since.get_or_insert(seconds));
    }
    longest
}

fn cpu_ticks(proc: &std::path::Path) -> anyhow::Result<(u64, u64)> {
    let stat = fs::read_to_string(proc.join("stat")).context("read backend CPU")?;
    let (_, rest) = stat.rsplit_once(')').context("malformed /proc stat")?;
    let mut fields = rest.split_whitespace().skip(11);
    Ok((
        fields.next().context("missing utime")?.parse()?,
        fields.next().context("missing stime")?.parse()?,
    ))
}

#[derive(Serialize)]
pub(super) struct Outcome {
    pub(super) status: &'static str,
    pub(super) seconds: f64,
    pub(super) loadavg: String,
    pub(super) completed_sessions: usize,
    pub(super) failures: usize,
    pub(super) first_error: Option<String>,
    pub(super) crash_recovery: Option<super::crash::Recovery>,
}

pub(super) async fn report(
    args: &Args,
    shared: &Shared,
    observer: Observer,
    backend_stderr: String,
    mut outcome: Outcome,
) -> anyhow::Result<()> {
    let mut delta = Latency::default();
    let mut step = Latency::default();
    let mut live_frames = 0;
    let subscribed = !matches!(args.subscribers, Subscribers::None);
    let streams = shared.streams.iter().enumerate().map(|(index, metrics)| {
        let metrics = metrics.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        delta.merge(&metrics.delta);
        step.merge(&metrics.steps);
        live_frames += metrics.live_frames;
        json!({
            "index": index, "completed_steps": metrics.steps.count,
            "live_part_appended_frames": subscribed.then_some(metrics.live_frames),
            "live_part_appended_frames_per_sec": subscribed.then_some(metrics.live_frames as f64 / outcome.seconds),
            "live_part_appended_frames_max_1s": subscribed.then_some(metrics.live_window_peak),
        })
    }).collect::<Vec<_>>();
    if shared.load.rotate_sessions {
        // Each completed turn belongs to a distinct session in rotation mode.
        outcome.completed_sessions = step.count as usize;
    }
    let committed_events = observer
        .samples
        .iter()
        .rev()
        .find_map(|s| s.committed_events);
    let max_commit_stall_secs = max_commit_stall_secs(observer.samples.iter().map(|s| {
        (
            s.seconds,
            s.committed_events,
            s.admitted_turns > 0 || s.provider_in_flight > 0,
        )
    }));
    let max_wal_bytes = observer.samples.iter().map(|s| s.wal_bytes).max();
    let final_sample = observer.samples.last().context("no process sample")?;
    let report = json!({
        "schema_version": 1, "options": args, "load": shared.load, "outcome": outcome,
        "backend_pid": observer.backend_pid, "backend_stderr": backend_stderr,
        "peak_rss_mib": final_sample.rss_high_water_mib, "final_rss_mib": final_sample.rss_mib,
        "committed_events": committed_events,
        "committed_events_per_sec": committed_events.map(|count| count as f64 / final_sample.seconds),
        "max_commit_stall_secs": max_commit_stall_secs, "max_wal_bytes": max_wal_bytes,
        "peak_admitted_turns": shared.activity.admitted.peak.load(Relaxed),
        "peak_active_provider_streams": shared.activity.active.peak.load(Relaxed),
        "peak_active_provider_streams_by_depth": shared.activity.active_by_depth.each_ref().map(|gauge| gauge.peak.load(Relaxed)),
        "root_provider_requests": shared.activity.requests.load(Relaxed),
        "title_provider_requests": shared.activity.title_requests.load(Relaxed),
        "observed_tool_results": shared.activity.tool_results.load(Relaxed),
        "verified_fixture_reads": shared.activity.verified_reads.load(Relaxed),
        "emitted_delta_frames": shared.activity.emitted.load(Relaxed),
        "emitted_logical_tokens": shared.activity.tokens.load(Relaxed),
        "live_part_appended_frames": subscribed.then_some(live_frames),
        "live_part_appended_frames_per_sec": subscribed.then_some(live_frames as f64 / outcome.seconds),
        "delta_latency_ms": delta.summary(), "step_latency_ms": step.summary(),
        "subscription_resyncs": shared.resyncs.load(Relaxed),
        "grpc_event_frames": shared.activity.grpc_frames.load(Relaxed),
        "grpc_resyncs": shared.activity.grpc_resyncs.load(Relaxed),
        "replay_reads": shared.activity.replay_reads.load(Relaxed),
        "rotated_sessions": shared.activity.rotated_sessions.load(Relaxed),
        "offered_turns": shared.activity.offered_turns.load(Relaxed),
        "accepted_turns": shared.activity.accepted_turns.load(Relaxed),
        "http_429": shared.activity.http_shed.load(Relaxed),
        "grpc_resource_exhausted": shared.activity.grpc_shed.load(Relaxed),
        "terminal_overload": shared.activity.terminal_overload.load(Relaxed),
        "streams": streams, "samples": observer.samples,
    });
    let encoded = serde_json::to_string_pretty(&report)?;
    if let Some(path) = &args.out {
        tokio::fs::write(path, format!("{encoded}\n"))
            .await
            .with_context(|| format!("write {}", path.display()))?;
    }
    let output = format!(
        "| Mode | Status | Streams | Peak provider | Steps | Events/s | Delta p95 ms | Step p95 ms | Peak RSS MiB |\n|---|---|---:|---:|---:|---:|---:|---:|---:|\n| {:?} | {} | {} | {} | {} | {} | {} | {} | {:.1} |\n\n```json\n{encoded}\n```\n",
        args.mode,
        outcome.status,
        shared.load.concurrent_streams,
        report["peak_active_provider_streams"],
        step.count,
        report["committed_events_per_sec"],
        report["delta_latency_ms"]["p95"],
        report["step_latency_ms"]["p95"],
        final_sample.rss_high_water_mib
    );
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write as _;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(output.as_bytes())?;
        stdout.flush()
    })
    .await
    .context("report stdout writer task failed")??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_flat_commit_watermark_during_active_work() {
        let samples = [
            (0.0, Some(0), true),
            (5.0, Some(12), true),
            (34.0, Some(12), true),
            (35.0, Some(13), true),
            (47.0, Some(13), false),
            (60.0, Some(13), true),
            (91.0, None, true),
            (92.0, Some(13), true),
        ];
        assert_eq!(max_commit_stall_secs(samples.into_iter()), 32.0);
    }

    #[test]
    fn histogram_summarizes_marked_frames() {
        assert_eq!(parse_marker("2:1234~ x"), Some((2, 1234)));
        let mut latency = Latency::default();
        assert!(latency.summary()["p99"].is_null());
        for us in [0, 31, 32, 63, 64, 1000] {
            latency.record(us);
        }
        assert_eq!(
            latency.summary(),
            json!({"samples":6,"p50":0.033,"p95":1.0,"p99":1.0,"max":1.0})
        );
    }
}
