//! Bundle-driven turns (`HostTurnRunner::run_turn`), the user's own tool
//! calls (`HostTurnRunner::run_user_tool_call`), agent model resolution
//! (`HostCatalogReader::resolve_agent_model`) and agent lookup (`get_agent`)
//! on the app host.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_app::{
    BuiltSessionEngine, InvocationPolicy, agent_with_model, build_session_engine_pure,
    config::EngineSettings, open_store,
};
use hya_engine::CreateSession;
use hya_proto::{ActorClaim, ActorEpoch, AgentName, ModelRef, OwnerRunId, SessionId, SessionKind};
use hya_provider::{DevProvider, ProviderRouter};
use hya_runtime_abi::{
    AgentModelRequest, BundleClaimLease, BundleClaimRequest, HostError, HostRuntime, TurnStart,
    TurnStartRequest,
};
use tokio_util::sync::CancellationToken;

struct Fixture {
    built: BuiltSessionEngine,
    host: Arc<dyn HostRuntime>,
    root: SessionId,
    child: SessionId,
}

async fn fixture() -> Fixture {
    let mut agent = agent_with_model("hya/offline", None);
    agent.workdir = std::env::temp_dir();
    let built = build_session_engine_pure(
        open_store("").await.unwrap(),
        ProviderRouter::new().with(Arc::new(DevProvider::new())),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (InvocationPolicy::default(), EngineSettings::default()),
    )
    .await
    .unwrap();
    let create = |parent| CreateSession {
        parent,
        agent: agent.name.clone(),
        model: agent.model.clone(),
        workdir: agent.workdir.to_string_lossy().into_owned(),
        project: None,
        kind: SessionKind::Project,
    };
    let root = built.engine().create(create(None)).await.unwrap();
    let child = built.engine().create(create(Some(root))).await.unwrap();
    let host = built.host_runtime();
    Fixture {
        built,
        host,
        root,
        child,
    }
}

async fn fence(host: &dyn HostRuntime, session: SessionId, root: SessionId) -> BundleClaimLease {
    host.bundle_storage()
        .acquire_claim(BundleClaimRequest {
            bundle: hya_proto::SESSION_FENCE_CLAIMS.into(),
            resource_key: session.to_string(),
            owner_id: OwnerRunId::new().as_uuid().to_string(),
            ttl_millis: 60_000,
            metadata: serde_json::json!({ "root_session_id": root.to_string() }),
        })
        .await
        .unwrap()
}

fn as_claim(lease: &BundleClaimLease) -> ActorClaim {
    ActorClaim {
        actor_id: lease.resource_key.parse().unwrap(),
        epoch: ActorEpoch::from_storage(lease.epoch),
        owner_run_id: serde_json::from_value(lease.owner_id.clone().into()).unwrap(),
    }
}

fn prompted(session: SessionId, claim: Option<ActorClaim>, start: TurnStart) -> TurnStartRequest {
    TurnStartRequest {
        session,
        prompt: Some("go".into()),
        agent: None,
        model: None,
        system_override: None,
        metadata: None,
        actor_claim: claim,
        guidance: None,
        route: None,
        start,
    }
}

async fn log_len(fx: &Fixture, session: SessionId) -> usize {
    fx.host
        .session_store()
        .read_events(session, None, None)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_superseded_fence_refuses_the_turn_without_admitting_its_prompt() {
    let mut fx = fixture().await;
    let first = fence(fx.host.as_ref(), fx.child, fx.root).await;
    fx.host
        .bundle_storage()
        .release_claim(&first)
        .await
        .unwrap();
    let _current = fence(fx.host.as_ref(), fx.child, fx.root).await;
    let before = log_len(&fx, fx.child).await;

    let refused = fx
        .host
        .turn_runner()
        .run_turn(
            prompted(fx.child, Some(as_claim(&first)), TurnStart::Always),
            CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(refused, Err(HostError::StaleClaim(_))),
        "{refused:?}"
    );
    assert_eq!(log_len(&fx, fx.child).await, before);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fenced_turn_needs_a_parent_session() {
    let mut fx = fixture().await;
    let lease = fence(fx.host.as_ref(), fx.root, fx.root).await;
    let before = log_len(&fx, fx.root).await;

    let refused = fx
        .host
        .turn_runner()
        .run_turn(
            prompted(fx.root, Some(as_claim(&lease)), TurnStart::Always),
            CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(refused, Err(HostError::InvalidInput(_))),
        "{refused:?}"
    );
    assert_eq!(log_len(&fx, fx.root).await, before);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn if_idle_on_a_busy_session_is_a_conflict_that_admits_nothing() {
    let mut fx = fixture().await;
    let lease = fence(fx.host.as_ref(), fx.child, fx.root).await;
    let before = log_len(&fx, fx.child).await;
    let _active = fx.built.engine().try_begin_turn(fx.child).unwrap();

    let refused = fx
        .host
        .turn_runner()
        .run_turn(
            prompted(fx.child, Some(as_claim(&lease)), TurnStart::IfIdle),
            CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(refused, Err(HostError::Conflict(_))),
        "{refused:?}"
    );
    assert_eq!(log_len(&fx, fx.child).await, before);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn resolve_agent_model_follows_the_task_spawn_precedence() {
    let mut fx = fixture().await;
    let resolve = |agent: &str, model: Option<&str>, effort: Option<&str>| {
        fx.host
            .catalog_reader()
            .resolve_agent_model(AgentModelRequest {
                parent: fx.root,
                agent: AgentName::new(agent),
                model: model.map(ModelRef::new),
                category: None,
                effort: effort.map(str::to_string),
            })
    };
    // Base model, then the request's model matched against the catalog,
    // then the request's effort over a model's `#effort` suffix.
    assert_eq!(
        resolve("hya-scout", None, None).await.unwrap(),
        ModelRef::new("hya/offline")
    );
    assert_eq!(
        resolve("hya-scout", Some("offline#low"), None)
            .await
            .unwrap(),
        ModelRef::new("hya/offline#low")
    );
    assert_eq!(
        resolve("hya-scout", Some("offline#low"), Some("high"))
            .await
            .unwrap(),
        ModelRef::new("hya/offline#high")
    );
    assert!(matches!(
        resolve("no-such-agent", None, None).await,
        Err(HostError::InvalidInput(_))
    ));
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn user_tool_call_runs_without_asking_and_refuses_a_busy_session() {
    let fx = fixture().await;
    let file = std::env::temp_dir().join(format!("hya-own-call-{}.txt", fx.root));
    let command = format!("printf own > '{}'", file.display());

    // The default policy asks for `bash`; the user's own command does not.
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fx.host.turn_runner().run_user_tool_call(
            fx.root,
            "bash".into(),
            serde_json::json!({ "command": command }),
        ),
    )
    .await
    .expect("an own call never waits on an ask")
    .unwrap();
    assert_eq!(outcome.session, fx.root);
    assert_eq!(outcome.finish_reason, Some(hya_proto::FinishReason::Stop));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "own");
    std::fs::remove_file(&file).unwrap();

    let _active = fx.built.engine().try_begin_turn(fx.root).unwrap();
    let refused = fx
        .host
        .turn_runner()
        .run_user_tool_call(
            fx.root,
            "bash".into(),
            serde_json::json!({ "command": "true" }),
        )
        .await;
    assert!(
        matches!(refused, Err(HostError::Conflict(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn get_agent_returns_the_prepared_agent_of_the_session_catalog() {
    let mut fx = fixture().await;
    let catalog = fx.host.catalog_reader();
    let scout = catalog
        .get_agent(&AgentName::new("hya-scout"), Some(fx.child))
        .await
        .unwrap()
        .expect("hya-scout is a catalog agent");
    assert_eq!(scout.id, AgentName::new("hya-scout"));
    assert!(
        catalog
            .get_agent(&AgentName::new("no-such-agent"), Some(fx.child))
            .await
            .unwrap()
            .is_none()
    );
    fx.built.shutdown().await.unwrap();
}

type ProbeLog = Arc<std::sync::Mutex<Vec<(&'static str, hya_proto::Envelope)>>>;
type ProbeBus = Arc<std::sync::Mutex<tokio::sync::broadcast::Receiver<hya_proto::Envelope>>>;

/// Logs, in order, every live envelope the `event` hook chain delivers and,
/// before each, the envelopes the bus delivered since the last entry.
struct EventProbe {
    log: ProbeLog,
    bus: ProbeBus,
}

fn drain_bus(bus: &ProbeBus, log: &mut Vec<(&'static str, hya_proto::Envelope)>) {
    let mut bus = bus.lock().unwrap();
    while let Ok(envelope) = bus.try_recv() {
        log.push(("bus", envelope));
    }
}

#[async_trait::async_trait]
impl hya_engine::NativeHook for EventProbe {
    fn id(&self) -> &str {
        "event-probe"
    }
    fn hook_points(&self) -> &[hya_engine::HookPoint] {
        &[hya_engine::HookPoint::EventObserve]
    }
    fn on_event(&self, envelope: &hya_proto::Envelope) {
        let mut log = self.log.lock().unwrap();
        drain_bus(&self.bus, &mut log);
        log.push(("hook", envelope.clone()));
    }
}

/// Both bundle write methods publish each committed envelope once, with its
/// committed seq, to the `event` hooks and then to the bus, in commit order.
#[tokio::test]
async fn a_bundle_append_reaches_the_event_hooks_once_per_committed_envelope() {
    let mut fx = fixture().await;
    let log = ProbeLog::default();
    let bus: ProbeBus = Arc::new(std::sync::Mutex::new(fx.built.engine().bus().subscribe()));
    let probe = hya_engine::RuntimeSource::new(
        hya_engine::RuntimeSourceId::plugin("event-probe"),
        [7; 32],
        Arc::new(()),
        Vec::new(),
    )
    .with_hooks(Arc::new(EventProbe {
        log: Arc::clone(&log),
        bus: Arc::clone(&bus),
    }));
    fx.built
        .engine()
        .runtime_registry()
        .refresh(|candidate| candidate.upsert_sources(vec![probe]))
        .unwrap();
    let fact = |session: SessionId, n: u32| hya_proto::Event::Extension {
        session,
        bundle: "acme/probe".to_owned(),
        kind: "fact".to_owned(),
        payload: serde_json::json!({ "n": n }),
    };
    let store = fx.host.session_store();

    let mut appended = store
        .append_events(fx.root, None, vec![fact(fx.root, 1), fact(fx.root, 2)])
        .await
        .unwrap();
    appended.extend(
        store
            .append_batch(hya_runtime_abi::AppendBatch {
                events: vec![(fx.child, fact(fx.child, 3)), (fx.root, fact(fx.root, 4))],
                ..Default::default()
            })
            .await
            .unwrap()
            .envelopes,
    );

    let mut log = std::mem::take(&mut *log.lock().unwrap());
    drain_bus(&bus, &mut log);
    let delivered: Vec<_> = log
        .iter()
        .filter(|(_, envelope)| {
            matches!(envelope.event.session(), Some(s) if s == fx.root || s == fx.child)
        })
        .map(|(to, envelope)| (*to, envelope.seq))
        .collect();
    assert_eq!(appended.len(), 4);
    assert!(appended.iter().all(|envelope| envelope.seq.0 > 0));
    assert_eq!(
        delivered,
        appended
            .iter()
            .flat_map(|envelope| [("hook", envelope.seq), ("bus", envelope.seq)])
            .collect::<Vec<_>>()
    );
    fx.built.shutdown().await.unwrap();
}
