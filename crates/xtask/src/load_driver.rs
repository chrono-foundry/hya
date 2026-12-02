//! Offline whole-process performance harness.

mod backend;
mod metrics;
mod provider;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use clap::{Parser, ValueEnum};
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout_at};

use self::metrics::StreamMetrics;
use self::provider::PROMPT;

const MIN_NOFILE: u64 = 4096;

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Preset {
    Ci,
    Target,
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Bare,
    Default,
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Subscribers {
    None,
    Global,
    PerSession,
}

#[derive(Debug, Parser, Serialize)]
#[command(
    name = "load-driver",
    about = "Measure a real hya process against an offline synthetic SSE provider"
)]
struct Args {
    #[arg(long, value_enum, default_value = "ci")]
    preset: Preset,
    #[arg(long, value_enum, default_value = "bare")]
    mode: Mode,
    #[arg(long, value_enum, default_value = "per-session")]
    subscribers: Subscribers,
    #[arg(long, default_value = "target/release/hya")]
    hya_bin: PathBuf,
    /// hya-bundles checkout with prebuilt release libraries.
    #[arg(long, conflicts_with = "data_dir")]
    bundles_dir: Option<PathBuf>,
    /// Hya data root containing an installed default bundle registry.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    concurrent_streams: Option<usize>,
    #[arg(long)]
    tokens_per_sec: Option<u32>,
    #[arg(long)]
    tool_calls_per_step: Option<u32>,
    #[arg(long)]
    tokens_per_frame: Option<u32>,
    #[arg(long)]
    tokens_per_step: Option<u32>,
    #[arg(long)]
    steps: Option<u32>,
    #[arg(long, default_value_t = 0)]
    padding_bytes: u32,
    /// Stop collecting after this many seconds of load.
    #[arg(long)]
    duration_secs: Option<u64>,
    /// Hard deadline including fixture setup and backend startup.
    #[arg(long)]
    timeout_secs: Option<u64>,
    /// Also write the JSON report to this path.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Clone, Serialize)]
struct Load {
    concurrent_streams: usize,
    tokens_per_sec: u32,
    tool_calls_per_step: u32,
    tokens_per_frame: u32,
    tokens_per_step: u32,
    steps_per_session: u32,
    padding_bytes: u32,
}

impl Load {
    fn ci() -> Self {
        Self {
            concurrent_streams: 8,
            tokens_per_sec: 500,
            tool_calls_per_step: 16,
            tokens_per_frame: 1,
            tokens_per_step: 250,
            steps_per_session: 1,
            padding_bytes: 0,
        }
    }

    fn from_args(args: &Args) -> anyhow::Result<Self> {
        let base = match args.preset {
            Preset::Ci => Self::ci(),
            Preset::Target => Self {
                concurrent_streams: 1_000,
                tokens_per_sec: 5_000,
                tool_calls_per_step: 2_560,
                tokens_per_step: 5_000,
                ..Self::ci()
            },
        };
        let load = Self {
            concurrent_streams: args.concurrent_streams.unwrap_or(base.concurrent_streams),
            tokens_per_sec: args.tokens_per_sec.unwrap_or(base.tokens_per_sec),
            tool_calls_per_step: args.tool_calls_per_step.unwrap_or(base.tool_calls_per_step),
            tokens_per_frame: args.tokens_per_frame.unwrap_or(base.tokens_per_frame),
            tokens_per_step: args.tokens_per_step.unwrap_or(base.tokens_per_step),
            steps_per_session: args.steps.unwrap_or(base.steps_per_session),
            padding_bytes: args.padding_bytes,
        };
        ensure!(
            load.concurrent_streams > 0
                && load.tokens_per_sec > 0
                && load.tokens_per_frame > 0
                && load.tokens_per_step > 0
                && load.steps_per_session > 0,
            "stream count, token rate, frame size, step size and step count must be positive"
        );
        Ok(load)
    }
}

fn check_nofile(soft: u64) -> anyhow::Result<()> {
    ensure!(
        soft >= MIN_NOFILE,
        "RLIMIT_NOFILE soft limit is {soft}; run `ulimit -n {MIN_NOFILE}` before starting load-driver (raise the hard limit if necessary)"
    );
    Ok(())
}

pub(super) fn preflight() -> anyhow::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes to a valid rlimit for the lifetime of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(std::io::Error::last_os_error()).context("read RLIMIT_NOFILE");
    }
    check_nofile(limit.rlim_cur)
}

#[derive(Default)]
struct Gauge {
    current: AtomicUsize,
    peak: AtomicUsize,
}

impl Gauge {
    fn enter(self: &Arc<Self>) -> GaugeGuard {
        let value = self.current.fetch_add(1, Relaxed) + 1;
        self.peak.fetch_max(value, Relaxed);
        GaugeGuard(self.clone())
    }
}

struct GaugeGuard(Arc<Gauge>);

impl Drop for GaugeGuard {
    fn drop(&mut self) {
        self.0.current.fetch_sub(1, Relaxed);
    }
}

struct Shared {
    origin: Instant,
    load: Load,
    activity: Activity,
    resyncs: AtomicU64,
    sessions: OnceLock<HashMap<String, usize>>,
    streams: Vec<Mutex<StreamMetrics>>,
}

impl Shared {
    fn new(load: Load) -> Self {
        Self {
            origin: Instant::now(),
            streams: (0..load.concurrent_streams)
                .map(|_| Mutex::default())
                .collect(),
            load,
            activity: Activity::default(),
            resyncs: AtomicU64::default(),
            sessions: OnceLock::new(),
        }
    }

    fn elapsed_us(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }
}

#[derive(Default)]
struct Activity {
    active: Arc<Gauge>,
    admitted: Arc<Gauge>,
    requests: AtomicU64,
    title_requests: AtomicU64,
    tool_results: AtomicU64,
    emitted: AtomicU64,
    tokens: AtomicU64,
}

async fn request_json(request: reqwest::RequestBuilder) -> anyhow::Result<Value> {
    let reply = request.send().await?;
    let status = reply.status();
    if !status.is_success() {
        bail!("HTTP {status}: {}", reply.text().await?);
    }
    Ok(reply.json().await?)
}

async fn run_session(
    client: Client,
    shared: Arc<Shared>,
    session: String,
    index: usize,
    base: String,
) -> anyhow::Result<()> {
    let url = format!("{base}/v2/sessions/{session}/turns");
    for _ in 0..shared.load.steps_per_session {
        let start = Instant::now();
        let turn = request_json(client.post(&url).json(&json!({
            "prompt": {"text": format!("{PROMPT}{index}")}
        })))
        .await
        .context("admit turn")?;
        let id = turn["turn"]["id"].as_str().context("missing turn id")?;
        let _admitted = shared.activity.admitted.enter();
        let wait = format!("{url}/{id}/wait?timeoutMs=1000");
        loop {
            let result = request_json(client.post(&wait))
                .await
                .context("wait for turn")?;
            match result["state"].as_str() {
                Some("TURN_STATE_FINISHED") => break,
                Some("TURN_STATE_ADMITTED" | "TURN_STATE_RUNNING") => {
                    sleep(Duration::from_millis(25)).await
                }
                _ => bail!("turn {id} ended unsuccessfully: {result}"),
            }
        }
        shared.streams[index]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .steps
            .record(start.elapsed().as_micros() as u64);
    }
    Ok(())
}

pub fn run(args: Vec<String>) -> anyhow::Result<()> {
    let args = match Args::try_parse_from(std::iter::once("load-driver".to_owned()).chain(args)) {
        Ok(args) => args,
        Err(error) if error.exit_code() == 0 => {
            error.print()?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    preflight()?;
    let load = Load::from_args(&args)?;
    let timeout_secs = args.timeout_secs.unwrap_or(match args.preset {
        Preset::Ci => 15,
        Preset::Target => 120,
    });
    ensure!(
        timeout_secs > 0 && args.duration_secs != Some(0),
        "duration and timeout must be positive"
    );
    ensure!(
        !matches!(args.preset, Preset::Target) || timeout_secs <= 120,
        "the target preset has a 120-second timeout ceiling"
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(execute(args, load, Duration::from_secs(timeout_secs)));
    runtime.shutdown_timeout(Duration::from_millis(200));
    result
}

async fn execute(args: Args, load: Load, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("timeout is too large")?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = timeout_at(deadline, measure(&args, load, deadline)) => {
            result.context("load-driver hard deadline expired during setup or report collection")?
        }
        _ = tokio::signal::ctrl_c() => bail!("load-driver interrupted"),
        _ = term.recv() => bail!("load-driver terminated"),
    }
}

async fn measure(args: &Args, load: Load, deadline: Instant) -> anyhow::Result<()> {
    let shared = Arc::new(Shared::new(load));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let provider_url = format!("http://{}/v1", listener.local_addr()?);
    let router = axum::Router::new()
        .route(
            "/v1/chat/completions",
            axum::routing::post(provider::completion),
        )
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(shared.clone());
    let provider = tokio::spawn(async move { axum::serve(listener, router).await });

    let (backend, url) = backend::Backend::start(args, &provider_url).await?;
    let client = Client::builder().no_proxy().build()?;
    let mut subscriptions = JoinSet::new();
    if matches!(args.subscribers, Subscribers::Global) {
        let stream = metrics::open(&client, format!("{url}/v2/events/stream")).await?;
        subscriptions.spawn(metrics::receive(stream, shared.clone()));
    }
    let mut preparing = JoinSet::new();
    for index in 0..shared.load.concurrent_streams {
        let (client, url, project) = (client.clone(), url.clone(), backend.project.clone());
        let per_session = matches!(args.subscribers, Subscribers::PerSession);
        preparing.spawn(async move {
            let created = request_json(
                client
                    .post(format!("{url}/v2/sessions"))
                    .json(&json!({"workdir": project, "model": "synthetic/model"})),
            )
            .await
            .context("create session")?;
            let session = created["session"]["id"]
                .as_str()
                .context("missing session id")?
                .to_owned();
            let stream = if per_session {
                Some(
                    metrics::open(
                        &client,
                        format!("{url}/v2/sessions/{session}/events/stream"),
                    )
                    .await?,
                )
            } else {
                None
            };
            Ok::<_, anyhow::Error>((index, session, stream))
        });
    }
    let mut sessions = Vec::with_capacity(shared.load.concurrent_streams);
    while let Some(result) = preparing.join_next().await {
        let (index, session, subscription) = result??;
        if let Some(response) = subscription {
            subscriptions.spawn(metrics::receive(response, shared.clone()));
        }
        sessions.push((index, session));
    }
    shared
        .sessions
        .get_or_init(|| sessions.iter().map(|(i, id)| (id.clone(), *i)).collect());
    let mut observer = metrics::Observer::new(&backend).await?;
    let loadavg = std::fs::read_to_string("/proc/loadavg")?.trim().to_owned();
    let started = Instant::now();
    let hard_stop = deadline
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(deadline);
    ensure!(started < hard_stop, "setup exhausted the load budget");
    let duration_end = args
        .duration_secs
        .and_then(|seconds| started.checked_add(Duration::from_secs(seconds)));
    let stop = duration_end.map_or(hard_stop, |end| hard_stop.min(end));
    let bounded = duration_end.is_some_and(|end| end <= hard_stop);
    observer.sample(&shared, started).await?;
    let mut turns = JoinSet::new();
    for (index, session) in sessions {
        turns.spawn(run_session(
            client.clone(),
            shared.clone(),
            session,
            index,
            url.clone(),
        ));
    }
    let mut interval = tokio::time::interval_at(
        started + Duration::from_millis(250),
        Duration::from_millis(250),
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut failures = 0;
    let mut first_error = None;
    let mut completed_sessions = 0;
    let mut status = loop {
        tokio::select! {
            () = tokio::time::sleep_until(stop) => break if bounded { "duration" } else { "timeout" },
            result = turns.join_next() => match result {
                Some(Ok(Ok(()))) => completed_sessions += 1,
                Some(result) => {
                    failures += 1;
                    first_error.get_or_insert_with(|| format!("{result:?}"));
                }
                None => break if failures == 0 { "completed" } else { "failed" },
            },
            result = subscriptions.join_next(), if !subscriptions.is_empty() => {
                failures += 1;
                first_error.get_or_insert_with(|| format!("event subscription ended: {result:?}"));
                break "failed";
            }
            _ = interval.tick() => {
                if let Err(error) = observer.sample(&shared, started).await {
                    failures += 1;
                    first_error.get_or_insert_with(|| format!("{error:#}"));
                    break "failed";
                }
            },
        }
    };
    let seconds = started.elapsed().as_secs_f64();
    if let Err(error) = observer.sample(&shared, started).await {
        if status != "failed" {
            status = "failed";
            failures += 1;
        }
        first_error.get_or_insert_with(|| format!("{error:#}"));
    }
    turns.shutdown().await;
    subscriptions.shutdown().await;
    drop(backend);
    provider.abort();
    let _ = provider.await;
    metrics::report(
        args,
        &shared,
        observer,
        metrics::Outcome {
            status,
            seconds,
            loadavg,
            completed_sessions,
            failures,
            first_error,
        },
    )
    .await?;
    ensure!(
        matches!(status, "completed" | "duration"),
        "load-driver {status}"
    );
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn nofile_preflight_checks_soft_limit() {
        assert!(check_nofile(4096).is_ok());
        let error = check_nofile(4095).unwrap_err().to_string();
        assert!(error.contains("4095"));
        assert!(error.contains("ulimit -n 4096"));
    }
}
