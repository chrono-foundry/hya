//! Offline whole-process performance harness.

mod backend;
mod crash;
mod metrics;
mod provider;

use std::collections::HashMap;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use clap::{Parser, ValueEnum};
use hya_api::v2::{
    CreateTurnRequest, CreateTurnResponse, PromptTurn, StreamFrame, StreamGlobalEventsRequest,
    create_turn_request::Kind, stream_frame::Frame,
};
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout_at};
use tonic::codegen::http::uri::PathAndQuery;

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
    /// Additional Config v3 settings appended to the fixture's config.toml.
    #[arg(long)]
    config_overlay: Option<PathBuf>,
    /// Trusted root used to verify a signed offline fixture registry.
    #[arg(long, requires = "data_dir")]
    sigstore_trusted_root: Option<PathBuf>,
    /// Open a global gRPC event subscriber alongside the configured SSE subscribers.
    #[arg(long)]
    grpc_subscriber: bool,
    /// Concurrent clients reading session event replay through the backend.
    #[arg(long, default_value_t = 0)]
    replay_readers: usize,
    /// Split submissions between HTTP and gRPC, recording explicit overload outcomes.
    #[arg(long)]
    offer_overload: bool,
    #[arg(long)]
    concurrent_streams: Option<usize>,
    /// Number of sessions to drive at depths 0, 1 and 2.
    #[arg(long, num_args = 3, conflicts_with = "concurrent_streams")]
    depth_streams: Option<Vec<usize>>,
    #[arg(long)]
    tokens_per_sec: Option<u32>,
    #[arg(long)]
    tool_calls_per_step: Option<u32>,
    /// Apply the tool batch to this many streams; defaults to every stream.
    #[arg(long)]
    tool_streams: Option<usize>,
    #[arg(long)]
    tokens_per_frame: Option<u32>,
    #[arg(long)]
    tokens_per_step: Option<u32>,
    /// Override the paced text length of streams that run the tool batch.
    #[arg(long)]
    tool_tokens_per_step: Option<u32>,
    #[arg(long)]
    steps: Option<u32>,
    #[arg(long, default_value_t = 0)]
    padding_bytes: u32,
    /// Stop collecting after this many seconds of load.
    #[arg(long, alias = "duration")]
    duration_secs: Option<u64>,
    /// Drive each completed turn's successor in a fresh session.
    #[arg(long, requires = "duration_secs")]
    rotate_sessions: bool,
    /// SIGKILL the backend at the duration cutoff and check the committed prefix after restart.
    #[arg(long, requires = "duration_secs")]
    crash_recovery: bool,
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
    depth_streams: [usize; 3],
    tokens_per_sec: u32,
    tool_calls_per_step: u32,
    tool_streams: usize,
    tokens_per_frame: u32,
    tokens_per_step: u32,
    tool_tokens_per_step: u32,
    steps_per_session: u32,
    padding_bytes: u32,
    rotate_sessions: bool,
}

impl Load {
    fn ci() -> Self {
        Self {
            concurrent_streams: 8,
            depth_streams: [8, 0, 0],
            tokens_per_sec: 500,
            tool_calls_per_step: 16,
            tool_streams: 8,
            tokens_per_frame: 1,
            tokens_per_step: 250,
            tool_tokens_per_step: 250,
            steps_per_session: 1,
            padding_bytes: 0,
            rotate_sessions: false,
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
        let depth_streams = if let Some(counts) = &args.depth_streams {
            let [root, child, grandchild] = counts.as_slice() else {
                bail!("depth-streams requires exactly three counts");
            };
            ensure!(
                *root > 0 && (*child > 0 || *grandchild == 0),
                "each populated depth needs a parent tier"
            );
            [*root, *child, *grandchild]
        } else {
            [
                args.concurrent_streams.unwrap_or(base.concurrent_streams),
                0,
                0,
            ]
        };
        let concurrent_streams = depth_streams.iter().try_fold(0_usize, |sum, &count| {
            sum.checked_add(count).context("stream count overflow")
        })?;
        let tokens_per_step = args.tokens_per_step.unwrap_or(base.tokens_per_step);
        let load = Self {
            concurrent_streams,
            depth_streams,
            tokens_per_sec: args.tokens_per_sec.unwrap_or(base.tokens_per_sec),
            tool_calls_per_step: args.tool_calls_per_step.unwrap_or(base.tool_calls_per_step),
            tool_streams: args.tool_streams.unwrap_or(concurrent_streams),
            tokens_per_frame: args.tokens_per_frame.unwrap_or(base.tokens_per_frame),
            tokens_per_step,
            tool_tokens_per_step: args.tool_tokens_per_step.unwrap_or(tokens_per_step),
            steps_per_session: args.steps.unwrap_or(if args.rotate_sessions {
                u32::MAX
            } else {
                base.steps_per_session
            }),
            padding_bytes: args.padding_bytes,
            rotate_sessions: args.rotate_sessions,
        };
        ensure!(
            load.concurrent_streams > 0
                && load.tokens_per_sec > 0
                && load.tokens_per_frame > 0
                && load.tokens_per_step > 0
                && load.tool_tokens_per_step > 0
                && load.steps_per_session > 0,
            "stream count, token rate, frame size, step size and step count must be positive"
        );
        ensure!(
            load.tool_streams <= load.concurrent_streams,
            "tool streams exceed the stream count"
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
    sessions: OnceLock<RwLock<HashMap<String, usize>>>,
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
    active_by_depth: [Arc<Gauge>; 3],
    admitted: Arc<Gauge>,
    requests: AtomicU64,
    title_requests: AtomicU64,
    tool_results: AtomicU64,
    verified_reads: AtomicU64,
    emitted: AtomicU64,
    tokens: AtomicU64,
    grpc_frames: AtomicU64,
    grpc_resyncs: AtomicU64,
    replay_reads: AtomicU64,
    offered_turns: AtomicU64,
    accepted_turns: AtomicU64,
    http_shed: AtomicU64,
    grpc_shed: AtomicU64,
    terminal_overload: AtomicU64,
    rotated_sessions: AtomicU64,
}

/// A gRPC client of the backend; the generated `hya.v2` message types are
/// enough, so no generated service client is needed.
type Grpc = tonic::client::Grpc<tonic::transport::Channel>;

async fn grpc(url: &str) -> anyhow::Result<Grpc> {
    let channel = tonic::transport::Endpoint::from_shared(url.to_owned())?
        .connect()
        .await?;
    Ok(Grpc::new(channel))
}

async fn request_json(request: reqwest::RequestBuilder) -> anyhow::Result<Value> {
    decode_reply(request.send().await?).await
}

async fn decode_reply(reply: reqwest::Response) -> anyhow::Result<Value> {
    let status = reply.status();
    if !status.is_success() {
        bail!("HTTP {status}: {}", reply.text().await?);
    }
    Ok(reply.json().await?)
}

async fn create_session(
    client: &Client,
    base: &str,
    project: &Path,
    parent: &str,
) -> anyhow::Result<String> {
    let created = request_json(client.post(format!("{base}/v2/sessions")).json(&json!({
        "workdir": project, "model": "synthetic/model", "parent": parent,
    })))
    .await
    .context("create session")?;
    Ok(created["session"]["id"]
        .as_str()
        .context("missing session id")?
        .to_owned())
}

type CurrentSessions = Arc<RwLock<Vec<String>>>;

struct Rotation {
    current: CurrentSessions,
    project: PathBuf,
    parent: String,
    per_session: bool,
}

struct TurnWorker {
    client: Client,
    shared: Arc<Shared>,
    base: String,
    offer_overload: bool,
    grpc: Option<Grpc>,
}

impl TurnWorker {
    async fn run(
        mut self,
        mut session: String,
        index: usize,
        rotation: Option<Rotation>,
    ) -> anyhow::Result<()> {
        for step in 0..self.shared.load.steps_per_session {
            let stream = if rotation
                .as_ref()
                .is_some_and(|rotation| rotation.per_session)
            {
                Some(
                    metrics::open(
                        &self.client,
                        format!("{}/v2/sessions/{session}/events/stream", self.base),
                    )
                    .await?,
                )
            } else {
                None
            };
            let started = Instant::now();
            let completed = if let Some(stream) = stream {
                let shared = self.shared.clone();
                tokio::select! {
                    result = self.turn(&session, index) => result?,
                    result = metrics::receive(stream, shared) => {
                        result.context("rotating session subscription ended")?;
                        unreachable!("receive only returns on error");
                    }
                }
            } else {
                self.turn(&session, index).await?
            };
            if completed {
                self.shared.streams[index]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .steps
                    .record(started.elapsed().as_micros() as u64);
                if let Some(rotation) = &rotation
                    && step + 1 < self.shared.load.steps_per_session
                {
                    session = create_session(
                        &self.client,
                        &self.base,
                        &rotation.project,
                        &rotation.parent,
                    )
                    .await
                    .context("rotate session")?;
                    self.shared
                        .sessions
                        .get()
                        .context("missing session routes")?
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(session.clone(), index);
                    rotation
                        .current
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)[index]
                        .clone_from(&session);
                    self.shared.activity.rotated_sessions.fetch_add(1, Relaxed);
                }
            }
        }
        Ok(())
    }

    async fn turn(&mut self, session: &str, index: usize) -> anyhow::Result<bool> {
        let Self {
            client,
            shared,
            base,
            offer_overload,
            grpc,
        } = self;
        let url = format!("{base}/v2/sessions/{session}/turns");
        let text = format!("{PROMPT}{index}");
        shared.activity.offered_turns.fetch_add(1, Relaxed);
        let id = if let Some(grpc) = grpc.as_mut() {
            let request = CreateTurnRequest {
                session: session.to_owned(),
                kind: Some(Kind::Prompt(PromptTurn {
                    text,
                    ..Default::default()
                })),
            };
            grpc.ready().await.context("gRPC turn channel")?;
            match grpc
                .unary::<_, CreateTurnResponse, _>(
                    tonic::Request::new(request),
                    PathAndQuery::from_static("/hya.v2.Turn/CreateTurn"),
                    tonic::codec::ProstCodec::default(),
                )
                .await
            {
                Ok(reply) => reply.into_inner().turn.context("missing gRPC turn")?.id,
                Err(error) if error.code() == tonic::Code::ResourceExhausted => {
                    shared.activity.grpc_shed.fetch_add(1, Relaxed);
                    return Ok(false);
                }
                Err(error) => return Err(error).context("admit gRPC turn"),
            }
        } else {
            let response = client
                .post(&url)
                .json(&json!({"prompt": {"text": text}}))
                .send()
                .await
                .context("admit HTTP turn")?;
            if *offer_overload && response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                shared.activity.http_shed.fetch_add(1, Relaxed);
                return Ok(false);
            }
            let turn = decode_reply(response).await.context("admit turn")?;
            turn["turn"]["id"]
                .as_str()
                .context("missing turn id")?
                .to_owned()
        };
        shared.activity.accepted_turns.fetch_add(1, Relaxed);
        let _admitted = shared.activity.admitted.enter();
        let wait = format!("{url}/{id}/wait?timeoutMs=1000");
        loop {
            let result = request_json(client.post(&wait))
                .await
                .context("wait for turn")?;
            match result["state"].as_str() {
                Some("TURN_STATE_FINISHED") => return Ok(true),
                Some("TURN_STATE_ADMITTED" | "TURN_STATE_RUNNING") => {
                    sleep(Duration::from_millis(25)).await
                }
                _ if *offer_overload && result["errorCode"] == "overloaded" => {
                    shared.activity.terminal_overload.fetch_add(1, Relaxed);
                    return Ok(false);
                }
                _ => bail!("turn {id} ended unsuccessfully: {result}"),
            }
        }
    }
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
    let default_timeout = match args.preset {
        Preset::Ci => 15,
        Preset::Target => 120,
    };
    let timeout_secs = args.timeout_secs.unwrap_or_else(|| {
        args.duration_secs.map_or(default_timeout, |seconds| {
            seconds.saturating_add(default_timeout)
        })
    });
    ensure!(
        timeout_secs > 0 && args.duration_secs != Some(0),
        "duration and timeout must be positive"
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
    let enabled: libc::c_int = 1;
    // SAFETY: the option points to a live c_int and the listener owns the fd.
    let status = unsafe {
        libc::setsockopt(
            listener.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&raw const enabled).cast(),
            std::mem::size_of_val(&enabled) as libc::socklen_t,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error()).context("enable synthetic TCP_NODELAY");
    }
    let provider_url = format!("http://{}/v1", listener.local_addr()?);
    let router = axum::Router::new()
        .route(
            "/v1/chat/completions",
            axum::routing::post(provider::completion),
        )
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(shared.clone());
    let provider = tokio::spawn(async move { axum::serve(listener, router).await });

    let (mut backend, url) = backend::Backend::start(args, &provider_url).await?;
    let client = Client::builder().no_proxy().build()?;
    let mut subscriptions = JoinSet::new();
    if matches!(args.subscribers, Subscribers::Global) {
        let stream = metrics::open(&client, format!("{url}/v2/events/stream")).await?;
        subscriptions.spawn(metrics::receive(stream, shared.clone()));
    }
    let mut sessions = Vec::with_capacity(shared.load.concurrent_streams);
    let mut parent = String::new();
    for count in shared.load.depth_streams {
        let start = sessions.len();
        let mut preparing = JoinSet::new();
        for index in start..start + count {
            let (client, url, project) = (client.clone(), url.clone(), backend.project.clone());
            let parent = parent.clone();
            let per_session =
                matches!(args.subscribers, Subscribers::PerSession) && !args.rotate_sessions;
            preparing.spawn(async move {
                let session = create_session(&client, &url, &project, &parent).await?;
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
                Ok::<_, anyhow::Error>((index, session, parent, stream))
            });
        }
        while let Some(result) = preparing.join_next().await {
            let (index, session, parent, subscription) = result??;
            if let Some(response) = subscription {
                subscriptions.spawn(metrics::receive(response, shared.clone()));
            }
            sessions.push((index, session, parent));
        }
        if let Some((_, session, _)) = sessions.get(start) {
            parent.clone_from(session);
        }
    }
    shared
        .sessions
        .get_or_init(|| RwLock::new(sessions.iter().map(|(i, id, _)| (id.clone(), *i)).collect()));
    let current: CurrentSessions = Arc::new(RwLock::new(vec![String::new(); sessions.len()]));
    for (index, session, _) in &sessions {
        current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[*index]
            .clone_from(session);
    }
    if args.grpc_subscriber {
        let mut events = grpc(&url).await?;
        events.ready().await?;
        let mut stream = events
            .server_streaming::<_, StreamFrame, _>(
                tonic::Request::new(StreamGlobalEventsRequest::default()),
                PathAndQuery::from_static("/hya.v2.Events/StreamGlobalEvents"),
                tonic::codec::ProstCodec::default(),
            )
            .await?
            .into_inner();
        let shared = shared.clone();
        subscriptions.spawn(async move {
            while let Some(frame) = stream.message().await? {
                match frame.frame {
                    Some(Frame::Event(_)) => {
                        shared.activity.grpc_frames.fetch_add(1, Relaxed);
                    }
                    Some(Frame::Resync(_)) => {
                        shared.activity.grpc_resyncs.fetch_add(1, Relaxed);
                    }
                    None => bail!("gRPC event stream delivered an empty frame"),
                }
            }
            bail!("gRPC event stream closed before load finished")
        });
    }
    if args.replay_readers > 0 {
        for index in 0..args.replay_readers {
            let (client, shared, current, base) = (
                client.clone(),
                shared.clone(),
                Arc::clone(&current),
                url.clone(),
            );
            subscriptions.spawn(async move {
                for index in (0..shared.load.concurrent_streams).cycle().skip(index) {
                    let session = current
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)[index]
                        .clone();
                    request_json(client.get(format!(
                        "{base}/v2/sessions/{session}/events?limit=1&includeRaw=true"
                    )))
                    .await
                    .context("read durable events")?;
                    shared.activity.replay_reads.fetch_add(1, Relaxed);
                    sleep(Duration::from_millis(100)).await;
                }
                Ok(())
            });
        }
    }
    let observe_resources = args.grpc_subscriber || args.replay_readers > 0;
    let mut observer = metrics::Observer::new(&backend, observe_resources).await?;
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
    let grpc_turns = if args.offer_overload {
        Some(grpc(&url).await?)
    } else {
        None
    };
    for (index, session, parent) in sessions {
        let rotation = args.rotate_sessions.then(|| Rotation {
            current: Arc::clone(&current),
            project: backend.project.clone(),
            parent,
            per_session: matches!(args.subscribers, Subscribers::PerSession),
        });
        turns.spawn(
            TurnWorker {
                client: client.clone(),
                shared: shared.clone(),
                base: url.clone(),
                offer_overload: args.offer_overload,
                grpc: grpc_turns.as_ref().filter(|_| index % 2 == 1).cloned(),
            }
            .run(session, index, rotation),
        );
    }
    let sample_period = Duration::from_millis(if observe_resources { 1000 } else { 250 });
    let mut interval = tokio::time::interval_at(started + sample_period, sample_period);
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
    let crash_recovery = if args.crash_recovery && status == "duration" {
        let active = shared.activity.active.current.load(Relaxed);
        let session = shared
            .sessions
            .get()
            .and_then(|sessions| {
                sessions
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .min()
                    .cloned()
            })
            .context("no session to replay")?;
        Some(crash::recover(&mut backend, &client, &session, active).await?)
    } else {
        None
    };
    turns.shutdown().await;
    subscriptions.shutdown().await;
    let backend_stderr = backend.finish()?;
    provider.abort();
    let _ = provider.await;
    metrics::report(
        args,
        &shared,
        observer,
        backend_stderr,
        metrics::Outcome {
            status,
            seconds,
            loadavg,
            completed_sessions,
            failures,
            first_error,
            crash_recovery,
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
