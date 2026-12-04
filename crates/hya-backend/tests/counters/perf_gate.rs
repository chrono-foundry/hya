//! Structural performance gate: deterministic work counters of one bare turn,
//! checked against the `structural.ht-0` ceilings in
//! `crates/xtask/perf-gate-baseline.json`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use eventsource_stream::Eventsource as _;
use futures::TryStreamExt as _;
use hya_backend::app::{InvocationPolicy, build_session_engine, config::EngineSettings};
use hya_backend::engine::{AgentSpec, BARE_AGENT_ID, CreateSession, SessionEngine};
use hya_bundle::BuiltinBundleSelection;
use hya_native_v3_wire::domain::{
    AgentName, Envelope, Event, FinishReason, MessageId, ModelRef, SessionId, SessionKind,
};
use hya_provider::{Decoder as _, OpenAiChatDecoder, ProviderRouter};
use hya_provider_test_support::{FakeProvider, FakeStep, oauth_round_retry_route};
use hya_store::{ExitDrainReport, SessionStore, bench};
use hya_tool::PermissionModel;
use serde_json::{Value, json};
use sqlx::{Connection as _, SqliteConnection, sqlite::SqliteConnectOptions};
use tokio_util::sync::CancellationToken;

const BASELINE: &str = include_str!("../../../xtask/perf-gate-baseline.json");
const MILESTONE: &str = "ht-0";

#[tokio::test]
async fn structural_counters_stay_within_the_baseline() {
    let _serial = super::serial().await;
    let baseline: Value = serde_json::from_str(BASELINE).unwrap();
    let ceilings = &baseline["structural"][MILESTONE];
    let dir = tempfile::tempdir().unwrap();
    let observed = tokio::time::timeout(Duration::from_secs(20), measure(dir.path()))
        .await
        .expect("structural fixture deadline")
        .unwrap();
    let mut table =
        String::from("| Counter | Observed | Ceiling | Result |\n|---|---:|---:|---|\n");
    let mut passed = true;
    for (key, value) in &observed {
        let ceiling = ceilings[key]
            .as_u64()
            .unwrap_or_else(|| panic!("no structural {MILESTONE} ceiling for {key}"));
        let ok = *value <= ceiling;
        passed &= ok;
        table.push_str(&format!(
            "| {key} | {value} | {ceiling} | {} |\n",
            if ok { "PASS" } else { "FAIL" }
        ));
    }
    assert_eq!(
        ceilings.as_object().map(serde_json::Map::len),
        Some(observed.len()),
        "the baseline row and the measured counters differ"
    );
    println!("{table}");
    assert!(passed, "structural performance regression\n{table}");
}

async fn fixture(
    dir: &Path,
    name: &str,
) -> anyhow::Result<(Arc<SessionEngine>, AgentSpec, SessionId)> {
    let mut first_round = (0..32)
        .map(|_| FakeStep::Text("fixture ".into()))
        .collect::<Vec<_>>();
    first_round.extend((0..16).map(|_| FakeStep::ToolCall {
        name: "read".into(),
        input: json!({"path": "input.txt"}),
    }));
    first_round.push(FakeStep::Finish(FinishReason::ToolCalls));
    let fake = FakeProvider::scripted_turns(vec![
        first_round,
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    fixture_with_router(
        dir,
        name,
        ProviderRouter::new().with(Arc::new(fake)),
        "fake/model",
    )
    .await
}

async fn fixture_with_router(
    dir: &Path,
    name: &str,
    router: ProviderRouter,
    model: &str,
) -> anyhow::Result<(Arc<SessionEngine>, AgentSpec, SessionId)> {
    std::fs::write(dir.join("input.txt"), "benchmark fixture\n")?;
    let db = dir.join(name);
    let store = SessionStore::connect(db.to_str().context("database path")?).await?;
    let agent = AgentSpec {
        name: AgentName::new(BARE_AGENT_ID),
        model: ModelRef::new(model),
        system_prompt: "Benchmark".into(),
        workdir: dir.into(),
        reasoning: None,
    };
    let mut settings = EngineSettings::default();
    settings.set_builtin_bundles(BuiltinBundleSelection::bare());
    let built = build_session_engine(
        store,
        router,
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (
            InvocationPolicy::default().with_model(PermissionModel::Danger),
            settings,
        ),
        hya_backend::app::EngineBuild {
            project_plugins: false,
            ..Default::default()
        },
    )
    .await?;
    let engine = built.engine();
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: dir.to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await?;
    Ok((engine, agent, session))
}

async fn turn(engine: &SessionEngine, agent: &AgentSpec, session: SessionId) -> anyhow::Result<()> {
    engine.admit_user_prompt(session, "measure".into()).await?;
    let finish = engine
        .run_turn(session, agent, CancellationToken::new())
        .await?;
    ensure!(
        finish == FinishReason::Stop,
        "unexpected finish: {finish:?}"
    );
    Ok(())
}

async fn measure(dir: &Path) -> anyhow::Result<BTreeMap<&'static str, u64>> {
    let trace = bench::enable();
    let (engine, agent, session) = fixture(dir, "events.db").await?;
    bench::warm(engine.store()).await?;
    let mut events = engine.bus().subscribe_stream();
    let before = bench::snapshot();
    turn(&engine, &agent, session).await?;
    let after = bench::snapshot();
    drop(trace);
    let mut live_text_deltas = 0;
    let mut durable_results = 0;
    loop {
        use tokio::sync::broadcast::error::TryRecvError;
        match events.try_recv() {
            Ok(event) if event.event.session() == Some(session) => match event.event {
                Event::TextDelta { .. } if event.seq.0 == 0 => live_text_deltas += 1,
                Event::ToolResult { .. } if event.seq.0 > 0 => durable_results += 1,
                _ => {}
            },
            Ok(_) => {}
            Err(TryRecvError::Empty) => break,
            Err(error) => return Err(error).context("observe fixture event bus"),
        }
    }
    ensure!(
        durable_results == 16,
        "expected 16 durable tool results, saw {durable_results}"
    );
    // The HTTP watch can read the projection concurrently with the turn.
    let (engine, agent, session) = fixture(dir, "wire.db").await?;
    let state =
        hya_backend::server::AppState::builder(engine.clone(), Arc::new(agent.clone())).build();
    let (server, response) = subscribe(state.clone(), session).await?;
    turn(&engine, &agent, session).await?;
    let log = engine.store().replay(session).await?;
    let fence = engine
        .store()
        .append_events(
            session,
            vec![Event::SessionTitled {
                session,
                title: "structural fence".into(),
            }],
        )
        .await?;
    let seq = fence.first().context("durable fence")?.seq.0;
    engine.publish_envelopes(fence);
    let live_part_appended_frames = count_frames(response, seq, &log).await?;
    state.shutdown().await;
    server.abort();
    let _ = server.await;
    Ok(BTreeMap::from([
        ("statements", after.statements - before.statements),
        ("transactions", after.transactions - before.transactions),
        (
            "projection_clones",
            after.projection_clones - before.projection_clones,
        ),
        ("live_text_deltas", live_text_deltas),
        ("live_part_appended_frames", live_part_appended_frames),
        ("stalled_queue_events", stalled_queue_depth(dir).await?),
        (
            "decoder_allocations_per_frame",
            decoder_allocations_per_frame()?,
        ),
        (
            "wire_body_serializations",
            retry_body_serializations(dir).await?,
        ),
    ]))
}

async fn retry_body_serializations(dir: &Path) -> anyhow::Result<u64> {
    use hya_native_v3_wire::domain::bench::phase;

    let (route, requests) = oauth_round_retry_route("fixture").await;
    let router = ProviderRouter::new().with_http(Arc::new(route));
    let (engine, agent, session) = fixture_with_router(dir, "retry.db", router, "fixture").await?;
    let counter = phase::WIRE_BODY_SERIALIZATIONS;
    phase::set_enabled(true);
    let before = phase::counters()[counter];
    let result = turn(&engine, &agent, session).await;
    phase::set_enabled(false);
    result?;
    ensure!(
        requests
            .lock()
            .map_err(|_| anyhow::anyhow!("retry requests poisoned"))?
            .len()
            == 3,
        "expected three HTTP attempts across the two opens"
    );
    let serializations = phase::counters()[counter] - before;
    ensure!(
        serializations > 0,
        "wire serialization probe did not record the request"
    );
    Ok(serializations)
}

/// Open the real HTTP session stream that observes the measured turn.
async fn subscribe(
    state: hya_backend::server::AppState,
    session: SessionId,
) -> anyhow::Result<(
    tokio::task::JoinHandle<std::io::Result<()>>,
    reqwest::Response,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            hya_backend::server::router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(format!(
            "http://{address}/v2/sessions/{session}/events/stream"
        ))
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?;
    Ok((server, response))
}

/// Live `partAppended` frames up to the durable fence, after checking that
/// every durable part and tool boundary arrived exactly once.
async fn count_frames(
    response: reqwest::Response,
    fence: u64,
    log: &[Envelope],
) -> anyhow::Result<u64> {
    let mut expected_parts = Vec::new();
    let mut expected_tools = Vec::new();
    for envelope in log {
        match envelope.event {
            Event::TextStart { .. } | Event::ToolInputStart { .. } => {
                expected_parts.push(envelope.seq.0)
            }
            Event::ToolCallRequested { .. }
            | Event::ToolResult { .. }
            | Event::ToolPartUpdated { .. } => {
                expected_tools.push(envelope.seq.0);
            }
            _ => {}
        }
    }

    let mut frames = response.bytes_stream().eventsource();
    let mut live_frames = 0;
    let mut parts = Vec::new();
    let mut tools = Vec::new();
    loop {
        let frame = frames
            .try_next()
            .await?
            .context("SSE ended before the durable fence")?;
        let frame: Value = serde_json::from_str(&frame.data)?;
        ensure!(
            frame.get("resync").is_none(),
            "SSE fixture unexpectedly resynced"
        );
        let Some(event) = frame.get("event") else {
            continue;
        };
        // Protojson omits the live-only sequence sentinel.
        let seq: u64 = event["seq"].as_str().unwrap_or("0").parse()?;
        if seq == fence {
            break;
        }
        if seq == 0 && event.get("partAppended").is_some() {
            live_frames += 1;
        }
        if seq > 0 && event.get("partStarted").is_some() {
            parts.push(seq);
        }
        if seq > 0 && event.get("toolStateChanged").is_some() {
            tools.push(seq);
        }
    }
    parts.sort_unstable();
    tools.sort_unstable();
    ensure!(
        parts == expected_parts,
        "SSE lost or duplicated durable partStarted frames"
    );
    ensure!(
        tools == expected_tools,
        "SSE lost or duplicated durable toolStateChanged frames"
    );
    Ok(live_frames)
}

/// Acknowledged event depth while an external writer holds SQLite.
async fn stalled_queue_depth(dir: &Path) -> anyhow::Result<u64> {
    let db = dir.join("queue.db");
    let path = db.to_str().context("queue fixture database path")?;
    let store = SessionStore::connect_with_write_timeout(path, Duration::from_millis(250)).await?;
    let session = SessionId::new();
    store
        .append_event(
            session,
            &Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new("hya-bare"),
                model: ModelRef::new("fake/model"),
                workdir: dir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            },
        )
        .await?;
    let mut external = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&db)
            .busy_timeout(Duration::from_secs(5)),
    )
    .await?;
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut external)
        .await?;
    let mut acknowledged = Vec::new();
    for index in 0..32 {
        acknowledged.extend(
            store
                .append_events(
                    session,
                    vec![Event::SessionTitled {
                        session,
                        title: format!("queued {index}"),
                    }],
                )
                .await?,
        );
    }
    let report = store.drain_for_exit(Duration::ZERO).await;
    sqlx::query("COMMIT").execute(&mut external).await?;
    let ExitDrainReport::Unpersisted { events, .. } = report else {
        anyhow::bail!("expected a stalled writer with queued events, got {report:?}");
    };
    ensure!(
        matches!(
            store.drain_for_exit(Duration::from_secs(5)).await,
            ExitDrainReport::Recovered { .. }
        ),
        "writer did not recover and drain"
    );
    let persisted = store.replay(session).await?;
    ensure!(
        persisted.get(1..) == Some(acknowledged.as_slice()),
        "writer recovery changed acknowledged replay"
    );
    Ok(events)
}

thread_local! {
    static ALLOCATIONS: Cell<Option<u64>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn count_allocation() {
    // The counter is thread-local so SQLite and Tokio workers cannot add noise.
    let _ = ALLOCATIONS.try_with(|count| {
        if let Some(value) = count.get() {
            count.set(Some(value + 1));
        }
    });
}

// SAFETY: allocation, reallocation and deallocation all delegate to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: the allocator caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: the allocator caller supplies a valid layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        // SAFETY: the pointer and layouts satisfy the allocator contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the pointer and layout identify a live System allocation.
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// Peak allocations to decode one warmed OpenAI Chat content frame.
fn decoder_allocations_per_frame() -> anyhow::Result<u64> {
    const FRAME: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"content":" tok"},"finish_reason":null}]}"#;

    let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
    decoder
        .push(FRAME)
        .context("prime the OpenAI Chat decoder")?;
    let mut peak = 0;
    for _ in 0..64 {
        ALLOCATIONS.set(Some(0));
        let decoded = decoder.push(std::hint::black_box(FRAME));
        let allocations = ALLOCATIONS
            .replace(None)
            .context("decoder allocation counter")?;
        ensure!(!decoded?.is_empty(), "decoder discarded the fixture delta");
        peak = peak.max(allocations);
    }
    Ok(peak)
}
