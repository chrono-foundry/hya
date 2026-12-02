//! Task lifecycle measurements through the real app composition, and their baseline gate.
//!
//! `hya/multi-agent` and `hya/agent-channels` load from compatible packages in the user registry,
//! as in a product build, and are reached only through public surfaces: the lead's `task` tool
//! call, the members' `read` and `report` tool calls (an offline scripted provider makes them),
//! and `POST /send` of `hya/agent-channels` through the host's BundleApi invoke path, as a client
//! sends. `spawn` and `revive` measure the same work as the core-supervisor bench they replace
//! (main at 8a7d52dc), so their wall times compare with its rows. `work` and `report+archive`
//! split a member's chain at a different point than main's did, so only their sum compares:
//!
//! - `spawn`: from the lead's turn start until every member asked for its first model round and
//!   the lead's `task` returned.
//! - `work`: release the members' first rounds and wait until each asks for its second round,
//!   which calls `report`. Main's member answered in that round and went idle within this phase.
//! - `report+archive`: release one member's `report` round at a time and wait for its
//!   `agent_archived`, as main submitted one report at a time (concurrent archives race on the
//!   root log's compare-and-swap). Reporting is only a member's own tool call (no BundleApi
//!   endpoint of `hya/multi-agent` submits a report), so this phase runs the second model round,
//!   the `report` tool's checks, the turn's end, and the archive with its model-written handoff,
//!   in series, where main ran the second round concurrently in `work`; that move counts against
//!   this bench in the sum.
//! - `revive`: `POST /send` to each archived member, until each revived member asks for its first
//!   model round. Each send waits for its member's wake: `/send` decides on the root log under
//!   compare-and-swap and a wake writes the root log, so overlapping them retries a varying number
//!   of times (5 runs at N=64: 5468 to 5696 statements; serialized, 5441 in each). Main overlapped
//!   the wakes with later sends, so its row also paid those retries, where this row pays each
//!   wake's latency in turn; which way that moves the wall time is not measured.
//!
//! Counts at N=64, main -> now:
//!
//! | phase | statements | transactions | events | projection_clones | why |
//! | --- | --- | --- | --- | --- | --- |
//! | spawn | 4094 -> 5080 | 395 -> 265 | 1162 -> 1227 | ~153 | members register in fenced `append_batch` writes that also mail their directives; reads go through the host runtime |
//! | work | 4485 -> 3136 | 832 -> 448 | 1152 -> 768 | 0 | ends when a member asks for its `report` round, which main's phase ran as its final answer |
//! | report+archive | 1344 -> 4608 | 64 -> 512 | 320 -> 896 | 64 | the member's `report` round, the report checks, and the archive batch with its model-written handoff; main called the supervisor's `submit_report` |
//! | revive | 5121 -> 5249 | 448 -> 256 | 1280 -> 1216 | 0 | the mail that wakes a member commits in its revival's batch |
//!
//! All seven collected counters (`statements`, `transactions`, `events`, `bytes`,
//! `projection_clones`, `projection_clone_bytes`, `mail_clone_bytes`) are required in
//! `lifecycle-baseline.json` and enforced by `--check`: omitting a counter fails the check.
//! Statements are the median of five runs. Transactions, events, and `mail_clone_bytes` must
//! match exactly; statements may drift by `2 + N/16`, and by `4 + N/8` on `work` rows (with
//! `spawn` statements merged in); bytes by `3·(N+1)`. On non-`spawn` rows, `projection_clones`
//! must match exactly (`0` on `work`/`revive`, `N` on `report+archive`) and
//! `projection_clone_bytes` within `0` (when baseline is `0`) or `3·(N+1)`. On `spawn` rows,
//! where concurrent wakes contend on the cached root projection, `projection_clones` and
//! `projection_clone_bytes` are gated by upper-bound ceilings (`baseline + 2 + N/2` clones and
//! `baseline + baseline/2 + 4096` bytes, reflecting the larger size of late root clones) so
//! improvements pass and regressions fail.
use anyhow::{Context, bail};
use hya_app::{
    InvocationPolicy, build_session_engine_without_project_plugins, config::EngineSettings,
};
use hya_bundle::{BuiltinBundleProfile, BuiltinBundleSelection};
use hya_engine::{AgentSpec, ApiMethod, BundleApiCall, CreateSession, SessionEngine};
use hya_proto::{AgentName, Envelope, Event, FinishReason, MessageId, ModelRef, SessionId};
use hya_provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::{
    SessionStore,
    bench::{Counts, snapshot},
};
use hya_tool::PermissionModel;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

/// The handoff `hya/multi-agent` asks the model for when it archives a member.
const HANDOFF: &str = "1. Goal\nAnswer\n2. Current state\nDone\n3. Files and code\nNone\n4. Decisions\nNone\n5. Pending tasks\nNone\n6. Next step\nnone";

/// A provider request reached the bench's control point.
enum Signal {
    /// The lead's round after `task`; it never answers.
    Lead,
    /// A member's work round (`read` plus a streamed answer), held by `work`.
    Work,
    /// A member's second round, which calls `report`; held by `report`.
    Report,
}

struct Script {
    n: usize,
    root: OnceLock<SessionId>,
    calls: Mutex<HashMap<SessionId, usize>>,
    work: Semaphore,
    report: Semaphore,
    signals: mpsc::UnboundedSender<Signal>,
}

fn tool_round(calls: impl IntoIterator<Item = (&'static str, Value)>) -> Vec<FakeStep> {
    let mut steps: Vec<FakeStep> = calls
        .into_iter()
        .map(|(name, input)| FakeStep::ToolCall {
            name: name.into(),
            input,
        })
        .collect();
    steps.push(FakeStep::Finish(FinishReason::ToolCalls));
    steps
}

impl Script {
    fn signal(&self, signal: Signal) {
        // The receiver lives until the measured phases end; later rounds are never awaited.
        let _ = self.signals.send(signal);
    }

    async fn gate(&self, signal: Signal, gate: &Semaphore) -> Result<(), ProviderError> {
        self.signal(signal);
        gate.acquire()
            .await
            .map_err(|e| ProviderError::Transport(e.to_string()))?
            .forget();
        Ok(())
    }

    async fn lead(&self, call: usize) -> Vec<FakeStep> {
        if call > 0 {
            self.signal(Signal::Lead);
            std::future::pending::<()>().await;
        }
        let tasks = (0..self.n)
            .map(|i| json!({"description": format!("worker {i:02}"), "prompt": "Read input.txt and answer.", "subagent_type": "bench-worker", "model": "fake"}))
            .collect::<Vec<_>>();
        tool_round([("task", json!({ "tasks": tasks }))])
    }

    async fn member(&self, call: usize) -> Result<Vec<FakeStep>, ProviderError> {
        Ok(if call.is_multiple_of(2) {
            self.gate(Signal::Work, &self.work).await?;
            let mut steps = vec![
                FakeStep::Text("Measured ".into()),
                FakeStep::Text("answer.".into()),
            ];
            steps.extend(tool_round([("read", json!({"path": "input.txt"}))]));
            steps
        } else {
            self.gate(Signal::Report, &self.report).await?;
            tool_round([("report", json!({"result": "Measured answer."}))])
        })
    }
}

#[async_trait::async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        FakeProvider::scripted(vec![]).capabilities(model)
    }
    async fn stream(
        &self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let steps = if request.tools.is_empty() {
            vec![
                FakeStep::Text(HANDOFF.into()),
                FakeStep::Finish(FinishReason::Stop),
            ]
        } else {
            let call = {
                let mut calls = self
                    .calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let call = calls.entry(session).or_default();
                *call += 1;
                *call - 1
            };
            if self.root.get() == Some(&session) {
                self.lead(call).await
            } else {
                self.member(call).await?
            }
        };
        Ok(Box::pin(futures::stream::iter(
            FakeProvider::materialize(&steps, session, message)
                .into_iter()
                .map(Ok),
        )))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Row {
    scenario: String,
    n: usize,
    phase: String,
    #[serde(default)]
    wall_ms: f64,
    counts: BTreeMap<String, u64>,
}
fn row(scenario: &str, n: usize, phase: &str, start: Instant, before: Counts) -> Row {
    let after = snapshot();
    Row {
        scenario: scenario.into(),
        n,
        phase: phase.into(),
        wall_ms: start.elapsed().as_secs_f64() * 1000.,
        counts: BTreeMap::from([
            ("statements".into(), after.statements - before.statements),
            (
                "transactions".into(),
                after.transactions - before.transactions,
            ),
            ("events".into(), after.events - before.events),
            ("bytes".into(), after.bytes - before.bytes),
            (
                "projection_clones".into(),
                after.projection_clones - before.projection_clones,
            ),
            (
                "projection_clone_bytes".into(),
                after.projection_clone_bytes - before.projection_clone_bytes,
            ),
            (
                "mail_clone_bytes".into(),
                after.mail_clone_bytes - before.mail_clone_bytes,
            ),
        ]),
    }
}
fn sample(n: usize) -> anyhow::Result<Vec<Row>> {
    let dir = std::env::temp_dir().join(format!("hya-lifecycle-{}", SessionId::new()));
    std::fs::create_dir(&dir)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(sample_in(n, &dir));
    drop(runtime);
    std::fs::remove_dir_all(&dir)?;
    result
}

/// Publish the installed bundle catalog plus a lead that may spawn `bench-worker`.
async fn publish_agents(engine: &SessionEngine) -> anyhow::Result<()> {
    use hya_bundle::{BundleCatalog, BundleSource, SourceFile};
    let packages = [
        ("bench-root", "main", "    can_spawn: [bench-worker]\n"),
        ("bench-worker", "subagent", ""),
    ]
    .into_iter()
    .map(|(id, role, extra)| {
        hya_bundle_tooling::prepare_package(BundleSource::new(
            format!("hya/{id}"),
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    format!("schema_version: 2\nkind: Bundle\nidentity:\n  id: hya/{id}\n  version: 0.0.0\n  publisher: hya\nagents:\n  - id: {id}\n    role: {role}\n    prompt: prompt.md\n{extra}").into_bytes(),
                ),
                SourceFile::new("prompt.md", b"Complete the task.".to_vec()),
            ],
        ))
    })
    .collect::<Result<Vec<_>, _>>()?;
    let registry_path = hya_app::bundle_registry_path();
    let registry = hya_app::bundle_registry::BundleRegistry::connect(
        registry_path.to_str().context("bundle registry path")?,
    )
    .await?;
    let snapshot = registry.snapshot_with_catalogs().await?;
    let mut verified = snapshot
        .bundles
        .iter()
        .filter(|row| {
            matches!(
                row.record.bundle_id.as_str(),
                "hya/multi-agent" | "hya/agent-channels"
            )
        })
        .map(|row| &row.prepared)
        .collect::<Vec<_>>();
    anyhow::ensure!(
        verified.len() == 2,
        "install hya/multi-agent and hya/agent-channels before running lifecycle-bench"
    );
    verified.extend(packages.iter());
    let catalog = BundleCatalog::from_verified_catalogs(&verified)?;
    engine
        .runtime_registry()
        .publish_catalog(Arc::new(hya_engine::AgentCatalog::new(Arc::new(catalog))?))?;
    Ok(())
}

/// What a phase has observed so far: control points reached and bus facts.
#[derive(Default)]
struct Tally {
    lead: usize,
    work: usize,
    report: usize,
    text_chunks: usize,
    archived: BTreeSet<String>,
}

struct Observer {
    root: SessionId,
    signals: mpsc::UnboundedReceiver<Signal>,
    events: broadcast::Receiver<Envelope>,
}

impl Observer {
    /// Fold signals and bus events into a fresh tally until `done`; any tool error fails.
    async fn until(&mut self, done: impl Fn(&Tally) -> bool) -> anyhow::Result<Tally> {
        let mut tally = Tally::default();
        while !done(&tally) {
            tokio::select! {
                signal = self.signals.recv() => match signal.context("provider dropped")? {
                    Signal::Lead => tally.lead += 1,
                    Signal::Work => tally.work += 1,
                    Signal::Report => tally.report += 1,
                },
                envelope = self.events.recv() => match envelope?.event {
                    Event::TextDelta { session, .. } if session != self.root => tally.text_chunks += 1,
                    Event::ToolError { message_text, .. } => bail!("tool failed: {message_text}"),
                    Event::Extension { bundle, kind, payload, .. }
                        if bundle == "hya/multi-agent" && kind == "agent_archived" =>
                    {
                        let handle = payload["handle"].as_str().context("agent_archived handle")?;
                        tally.archived.insert(handle.to_owned());
                    }
                    _ => {}
                },
            }
        }
        Ok(tally)
    }
}

async fn sample_in(n: usize, dir: &Path) -> anyhow::Result<Vec<Row>> {
    let _bench = hya_store::bench::enable();
    hya_bundle_tooling::install_source_preparer();
    std::fs::write(dir.join("input.txt"), "benchmark input\n")?;
    let store =
        SessionStore::connect(dir.join("events.db").to_str().context("database path")?).await?;
    let (signals, signal_rx) = mpsc::unbounded_channel();
    let provider = Arc::new(Script {
        n,
        root: OnceLock::new(),
        calls: Mutex::new(HashMap::new()),
        work: Semaphore::new(0),
        report: Semaphore::new(0),
        signals,
    });
    let agent = AgentSpec {
        name: AgentName::new("bench-root"),
        model: ModelRef::new("fake"),
        system_prompt: "Benchmark".into(),
        workdir: dir.into(),
        reasoning: None,
    };
    let mut settings = EngineSettings::default();
    settings.set_builtin_bundles(BuiltinBundleSelection {
        profile: BuiltinBundleProfile::Bare,
        enable: vec!["hya/multi-agent".into(), "hya/agent-channels".into()],
        disable: Vec::new(),
    });
    // Select only the two installed bundles measured by the benchmark.
    let mut built = build_session_engine_without_project_plugins(
        store,
        ProviderRouter::new().with(provider.clone()),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (
            InvocationPolicy::default().with_model(PermissionModel::Danger),
            settings,
        ),
    )
    .await?;
    let engine = built.engine();
    let root = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: dir.to_string_lossy().into(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await?;
    publish_agents(&engine).await?;
    provider
        .root
        .set(root)
        .map_err(|_| anyhow::anyhow!("root session set twice"))?;
    hya_store::bench::warm(engine.store()).await?;
    let mut observer = Observer {
        root,
        signals: signal_rx,
        events: engine.bus().subscribe_stream(),
    };
    let cancel = CancellationToken::new();
    let lead_engine = engine.clone();
    let lead_cancel = cancel.clone();
    let mut rows = vec![];
    let before = snapshot();
    let start = Instant::now();
    let lead = tokio::spawn(async move { lead_engine.run_turn(root, &agent, lead_cancel).await });
    let measured = async {
        observer.until(|t| t.work == n && t.lead == 1).await?;
        rows.push(row("A", n, "spawn", start, before));
        let mut handles = BTreeSet::new();
        for scenario in ["A", "B"] {
            if scenario == "B" {
                let before = snapshot();
                let start = Instant::now();
                for handle in &handles {
                    let sent = engine
                        .invoke_bundle_api(BundleApiCall {
                            bundle: "hya/agent-channels".into(),
                            method: ApiMethod::Post,
                            session: Some(root),
                            path: "/send".into(),
                            query: BTreeMap::new(),
                            body: json!({"to": handle, "body": "Read input.txt and answer."}),
                        })
                        .await?;
                    anyhow::ensure!(sent.status == 200, "send to {handle}: {}", sent.body);
                    observer.until(|t| t.work == 1).await?;
                }
                rows.push(row(scenario, n, "revive", start, before));
            }
            let before = snapshot();
            let start = Instant::now();
            provider.work.add_permits(n);
            let tally = observer.until(|t| t.report == n).await?;
            rows.push(row(scenario, n, "work", start, before));
            anyhow::ensure!(
                tally.text_chunks == 2 * n,
                "expected two streamed text chunks per member, got {}",
                tally.text_chunks
            );
            let before = snapshot();
            let start = Instant::now();
            // One member at a time, as main's bench reported: concurrent archives race on the
            // root log's compare-and-swap.
            handles.clear();
            for _ in 0..n {
                provider.report.add_permits(1);
                handles.append(&mut observer.until(|t| t.archived.len() == 1).await?.archived);
            }
            rows.push(row(scenario, n, "report+archive", start, before));
        }
        anyhow::Ok(())
    };
    let result = tokio::time::timeout(Duration::from_secs(120), measured).await;
    cancel.cancel();
    let _ = lead.await;
    built.shutdown().await?;
    result.context("lifecycle sample timed out")??;
    Ok(rows)
}

const DEFAULT_BASELINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/lifecycle-baseline.json");

const REQUIRED_METRICS: &[&str] = &[
    "bytes",
    "events",
    "mail_clone_bytes",
    "projection_clone_bytes",
    "projection_clones",
    "statements",
    "transactions",
];

pub fn run(args: Vec<String>) -> anyhow::Result<()> {
    let mut json_output = false;
    let mut baseline = None;
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json_output = true,
            "--check" => {
                let path = match args.peek() {
                    Some(next) if !next.starts_with('-') => args.next().unwrap_or_default(),
                    _ => DEFAULT_BASELINE.to_owned(),
                };
                baseline = Some(path);
            }
            _ => bail!("usage: lifecycle-bench [--json] [--check [baseline.json]]"),
        }
    }
    // Counts must not depend on this machine's config, nor on random handle names.
    let config = tempfile::tempdir()?;
    // SAFETY: no other thread exists yet; every sample starts its runtime afterwards.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", config.path());
        std::env::set_var("HYA_HANDLE_SEED", "0");
    }
    let mut rows = vec![];
    for n in [1, 16, 64] {
        rows.extend(sample(n)?);
    }
    if let Some(path) = baseline {
        check(&rows, serde_json::from_slice(&std::fs::read(path)?)?)?;
    }
    if json_output {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        println!(
            "scenario N phase wall_ms statements transactions events bytes projection_clones projection_clone_bytes mail_clone_bytes"
        );
        for r in rows {
            println!(
                "{} {} {} {:.3} {} {} {} {} {} {} {}",
                r.scenario,
                r.n,
                r.phase,
                r.wall_ms,
                r.counts["statements"],
                r.counts["transactions"],
                r.counts["events"],
                r.counts["bytes"],
                r.counts["projection_clones"],
                r.counts["projection_clone_bytes"],
                r.counts["mail_clone_bytes"]
            );
        }
    }
    Ok(())
}

/// Check `rows` against the `expected` baseline rows.
fn check(rows: &[Row], expected: Vec<Row>) -> anyhow::Result<()> {
    anyhow::ensure!(expected.len() == rows.len(), "baseline row count differs");
    let (mut actual_rows, mut expected_rows) = (rows.to_vec(), expected);
    merge_spawn_statements(&mut actual_rows);
    merge_spawn_statements(&mut expected_rows);
    for (a, b) in actual_rows.iter().zip(expected_rows.iter()) {
        check_row(a, b, a.phase == "work")?;
    }
    Ok(())
}

/// A spawned member's first wake starts before `task` returns, so its reads fall on either
/// side of the spawn/work boundary. Only the sum is stable: it is checked on the work row.
fn merge_spawn_statements(rows: &mut [Row]) {
    for i in 1..rows.len() {
        if rows[i - 1].phase == "spawn" && rows[i].phase == "work" {
            let spawn = rows[i - 1]
                .counts
                .insert("statements".into(), 0)
                .unwrap_or(0);
            *rows[i].counts.entry("statements".into()).or_default() += spawn;
        }
    }
}

/// `racing` rows (`work`, with `spawn` merged into it) vary slightly run to run with their
/// members' concurrent turns, and woken members still read when `spawn` ends. Their statements
/// may drift by `4 + N/8`, well below one statement per member. Every collected metric—including
/// `projection_clones`, `projection_clone_bytes`, and `mail_clone_bytes`—must be present in the
/// baseline and is enforced here (nothing is silently ignored).
fn check_row(actual: &Row, expected: &Row, racing: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        (actual.n, &actual.scenario, &actual.phase)
            == (expected.n, &expected.scenario, &expected.phase),
        "baseline row identity differs"
    );
    for metric in REQUIRED_METRICS {
        anyhow::ensure!(
            expected.counts.contains_key(*metric),
            "baseline row {} N={} {} missing required metric {metric}",
            expected.scenario,
            expected.n,
            expected.phase,
        );
    }
    for metric in actual.counts.keys() {
        anyhow::ensure!(
            expected.counts.contains_key(metric),
            "baseline row {} N={} {} omits collected metric {metric}",
            expected.scenario,
            expected.n,
            expected.phase,
        );
    }
    let is_spawn = actual.phase == "spawn";
    let n = actual.n as u64;
    for (metric, expected_value) in &expected.counts {
        let value = *actual
            .counts
            .get(metric)
            .with_context(|| format!("missing metric {metric}"))?;
        match metric.as_str() {
            "projection_clones" if is_spawn => {
                let ceiling = expected_value.saturating_add(2 + n / 2);
                anyhow::ensure!(
                    value <= ceiling,
                    "count regression: {} N={} {} {}={} baseline={} ceiling={}",
                    actual.scenario,
                    actual.n,
                    actual.phase,
                    metric,
                    value,
                    *expected_value,
                    ceiling
                );
            }
            "projection_clone_bytes" if is_spawn => {
                let ceiling = expected_value
                    .saturating_add(*expected_value / 2)
                    .saturating_add(4096);
                anyhow::ensure!(
                    value <= ceiling,
                    "count regression: {} N={} {} {}={} baseline={} ceiling={}",
                    actual.scenario,
                    actual.n,
                    actual.phase,
                    metric,
                    value,
                    *expected_value,
                    ceiling
                );
            }
            _ => {
                let tolerance = match metric.as_str() {
                    "statements" if racing => 4 + n / 8,
                    "statements" => 2 + n / 16,
                    "bytes" => 3 * (n + 1),
                    "projection_clone_bytes" if *expected_value > 0 => 3 * (n + 1),
                    _ => 0,
                };
                anyhow::ensure!(
                    value.abs_diff(*expected_value) <= tolerance,
                    "count regression: {} N={} {} {}={} baseline={} tolerance={}",
                    actual.scenario,
                    actual.n,
                    actual.phase,
                    metric,
                    value,
                    *expected_value,
                    tolerance
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bench runs through the real composition at `n = 1` and matches the
    /// baseline's `n = 1` rows. It runs in a child process of this test
    /// binary, which gets the fixed handle seed and empty config directory
    /// `run` sets for itself.
    #[test]
    #[ignore = "requires installed multi-agent and agent-channels bundles"]
    fn one_member_lifecycle_matches_the_baseline() -> anyhow::Result<()> {
        if std::env::var_os("HYA_HANDLE_SEED").is_none() {
            let config = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--ignored",
                    "--exact",
                    "lifecycle_bench::tests::one_member_lifecycle_matches_the_baseline",
                    "--nocapture",
                ])
                .env("XDG_CONFIG_HOME", config.path())
                .env("HYA_HANDLE_SEED", "0")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            anyhow::ensure!(
                output.status.success() && stdout.contains("1 passed"),
                "the n = 1 bench failed:\n{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let rows = sample(1)?;
        let baseline: Vec<Row> = serde_json::from_str(include_str!("../lifecycle-baseline.json"))?;
        check(
            &rows,
            baseline.into_iter().filter(|row| row.n == 1).collect(),
        )
    }

    fn full_counts(statements: u64, clones: u64, clone_bytes: u64) -> BTreeMap<String, u64> {
        BTreeMap::from([
            ("bytes".into(), 100),
            ("events".into(), 2),
            ("mail_clone_bytes".into(), 0),
            ("projection_clone_bytes".into(), clone_bytes),
            ("projection_clones".into(), clones),
            ("statements".into(), statements),
            ("transactions".into(), 1),
        ])
    }

    #[test]
    fn baseline_gates_all_seven_counts_and_rejects_omissions_or_clone_regressions()
    -> anyhow::Result<()> {
        let expected = Row {
            scenario: "A".into(),
            n: 1,
            phase: "report+archive".into(),
            wall_ms: 1.0,
            counts: full_counts(10, 1, 2000),
        };
        let mut actual = expected.clone();
        actual.wall_ms = 999999.0;
        actual.counts.insert("statements".into(), 12);
        actual.counts.insert("bytes".into(), 106);
        actual.counts.insert("projection_clone_bytes".into(), 2006);
        check_row(&actual, &expected, false)?;
        for (metric, value) in [
            ("bytes", 107),
            ("statements", 13),
            ("events", 3),
            ("transactions", 2),
            ("projection_clones", 2),
            ("projection_clone_bytes", 2007),
            ("mail_clone_bytes", 1),
        ] {
            let mut changed = expected.clone();
            changed.counts.insert(metric.into(), value);
            assert!(
                check_row(&changed, &expected, false).is_err(),
                "{metric} regression must fail"
            );
        }
        // Omitting clone counters from the baseline must fail instead of silently ignoring them.
        for omitted in [
            "projection_clones",
            "projection_clone_bytes",
            "mail_clone_bytes",
        ] {
            let mut partial_expected = expected.clone();
            partial_expected.counts.remove(omitted);
            assert!(
                check_row(&expected, &partial_expected, false).is_err(),
                "omitting {omitted} from baseline must fail check_row"
            );
        }
        // Spawn rows enforce upper-bound ceilings on projection_clones / projection_clone_bytes
        // (improvements pass, regressions fail).
        let spawn_expected = Row {
            scenario: "A".into(),
            n: 16,
            phase: "spawn".into(),
            wall_ms: 0.0,
            counts: full_counts(1000, 38, 460_000),
        };
        let mut spawn_better = spawn_expected.clone();
        spawn_better.counts.insert("projection_clones".into(), 20);
        spawn_better
            .counts
            .insert("projection_clone_bytes".into(), 200_000);
        check_row(&spawn_better, &spawn_expected, false)?;
        let mut spawn_regressed = spawn_expected.clone();
        spawn_regressed
            .counts
            .insert("projection_clones".into(), 49);
        assert!(
            check_row(&spawn_regressed, &spawn_expected, false).is_err(),
            "spawn projection_clones above ceiling must fail"
        );
        let mut spawn_bytes_regressed = spawn_expected.clone();
        spawn_bytes_regressed
            .counts
            .insert("projection_clone_bytes".into(), 694_097);
        assert!(
            check_row(&spawn_bytes_regressed, &spawn_expected, false).is_err(),
            "spawn projection_clone_bytes above ceiling must fail"
        );
        Ok(())
    }

    #[test]
    fn statement_tolerance_scales_with_fanout_and_widens_on_racing_rows() -> anyhow::Result<()> {
        for (n, racing, tolerance) in [
            (1, false, 2),
            (16, false, 3),
            (64, false, 6),
            (1, true, 4),
            (16, true, 6),
            (64, true, 12),
        ] {
            let expected = Row {
                scenario: "B".into(),
                n,
                phase: "work".into(),
                wall_ms: 0.0,
                counts: full_counts(1000, 0, 0),
            };
            let mut actual = expected.clone();
            for value in [1000 + tolerance, 1000 - tolerance] {
                actual.counts.insert("statements".into(), value);
                check_row(&actual, &expected, racing)?;
            }
            actual.counts.insert("statements".into(), 1001 + tolerance);
            assert!(
                check_row(&actual, &expected, racing).is_err(),
                "N={n} racing={racing} must reject SQL beyond {tolerance}"
            );
        }
        // Spawn statements count on the following work row, a racing row.
        let mut rows = vec![
            Row {
                scenario: "A".into(),
                n: 16,
                phase: "spawn".into(),
                wall_ms: 0.0,
                counts: full_counts(900, 38, 460_000),
            },
            Row {
                scenario: "A".into(),
                n: 16,
                phase: "work".into(),
                wall_ms: 0.0,
                counts: full_counts(100, 0, 0),
            },
        ];
        let expected = rows.clone();
        rows[0].counts.insert("statements".into(), 894);
        check(&rows, expected.clone())?;
        rows[0].counts.insert("statements".into(), 893);
        assert!(check(&rows, expected).is_err());
        Ok(())
    }
}
