use std::{collections::BTreeMap, path::Path, sync::Arc};

use anyhow::{Context as _, ensure};
use hya_app::{
    InvocationPolicy, build_session_engine_without_project_plugins, config::EngineSettings,
};
use hya_bundle::BuiltinBundleSelection;
use hya_engine::{AgentSpec, BARE_AGENT_ID, CreateSession, SessionEngine};
use hya_proto::{AgentName, Event, FinishReason, ModelRef, SessionId, SessionKind};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep, oauth_round_retry_route};
use hya_store::{SessionStore, bench};
use hya_tool::PermissionModel;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Counters {
    statements: u64,
    transactions: u64,
    projection_clones: u64,
    live_text_deltas: u64,
    decoder_allocations_per_frame: u64,
    live_part_appended_frames: u64,
    stalled_queue_events: u64,
    wire_body_serializations: u64,
}

impl Counters {
    fn rows(&self) -> [(&'static str, u64); 8] {
        [
            ("statements", self.statements),
            ("transactions", self.transactions),
            ("projection_clones", self.projection_clones),
            ("live_text_deltas", self.live_text_deltas),
            ("live_part_appended_frames", self.live_part_appended_frames),
            ("stalled_queue_events", self.stalled_queue_events),
            (
                "decoder_allocations_per_frame",
                self.decoder_allocations_per_frame,
            ),
            ("wire_body_serializations", self.wire_body_serializations),
        ]
    }
}

pub(super) fn check(limit: &Counters) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let observed = runtime
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(20), measure(dir.path())).await
        })
        .context("structural fixture deadline")??;
    println!("| Counter | Observed | Ceiling | Result |\n|---|---:|---:|---|");
    let mut passed = true;
    for ((key, value), (_, ceiling)) in observed.rows().into_iter().zip(limit.rows()) {
        let ok = within_ceiling(value, ceiling);
        passed &= ok;
        println!(
            "| {key} | {value} | {ceiling} | {} |",
            if ok { "PASS" } else { "FAIL" }
        );
    }
    println!("Pending probe: stream conversions");
    ensure!(passed, "structural performance regression");
    Ok(())
}

fn within_ceiling(value: u64, ceiling: u64) -> bool {
    value <= ceiling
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
    let built = build_session_engine_without_project_plugins(
        store,
        router,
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

async fn measure(dir: &Path) -> anyhow::Result<Counters> {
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
    let state = hya_server::AppState::new(engine.clone(), Arc::new(agent.clone()));
    let (server, response) = super::wire::subscribe(state.clone(), session).await?;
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
    let live_part_appended_frames = super::wire::count(response, seq, &log).await?;
    state.shutdown().await;
    server.abort();
    let _ = server.await;
    let stalled_queue_events = super::queue::depth(dir).await?;
    Ok(Counters {
        statements: after.statements - before.statements,
        transactions: after.transactions - before.transactions,
        projection_clones: after.projection_clones - before.projection_clones,
        live_text_deltas,
        live_part_appended_frames,
        stalled_queue_events,
        decoder_allocations_per_frame: super::decoder::allocations_per_frame()?,
        wire_body_serializations: retry_body_serializations(dir).await?,
    })
}

async fn retry_body_serializations(dir: &Path) -> anyhow::Result<u64> {
    use hya_proto::bench::phase;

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

#[cfg(test)]
mod tests {
    use super::within_ceiling;

    #[test]
    fn ceiling_accepts_improvements_and_rejects_regressions() {
        assert!(within_ceiling(0, 2));
        assert!(within_ceiling(2, 2));
        assert!(!within_ceiling(3, 2));
    }
}
