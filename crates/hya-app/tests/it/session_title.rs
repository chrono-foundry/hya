//! The `hya/session-title` bundle against the app host: its `event` hook sees
//! the first model turn (engine-emitted or host-appended), its call options
//! and model call cross from the bundle's runtime to the host's, and the
//! title lands on the log.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hya_app::{
    BuiltSessionEngine, InvocationPolicy, agent_with_model, build_session_engine_pure,
    config::EngineSettings, open_store,
};
use hya_engine::{AgentSpec, CreateSession};
use hya_proto::{AgentName, Event, MessageId, ModelRef, Role, SessionId, SessionKind};
use hya_provider::{
    Capabilities, CompletionRequest, DevProvider, EventStream, Provider, ProviderError,
    ProviderRouter,
};
use tokio::runtime::{Handle, Id};
use tokio_util::sync::CancellationToken;

const TITLE_MARKER: &str = "You are a title generator.";

/// The offline model, recording the Tokio runtime each title call runs on.
#[derive(Default)]
struct RuntimeRecorder {
    title_calls: Mutex<Vec<Id>>,
}

#[async_trait]
impl Provider for RuntimeRecorder {
    fn id(&self) -> &str {
        DevProvider.id()
    }
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        DevProvider.capabilities(model)
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        if req
            .system
            .as_deref()
            .is_some_and(|system| system.contains(TITLE_MARKER))
        {
            self.title_calls
                .lock()
                .unwrap()
                .push(Handle::current().id());
        }
        DevProvider.stream(req, session, message).await
    }
}

struct Fixture {
    built: BuiltSessionEngine,
    agent: AgentSpec,
    provider: Arc<RuntimeRecorder>,
}

async fn fixture() -> Fixture {
    hya_bundle_prepare::install_source_preparer();
    let mut agent = agent_with_model("hya/offline", None);
    agent.workdir = std::env::temp_dir();
    let provider = Arc::new(RuntimeRecorder::default());
    let built = build_session_engine_pure(
        open_store("").await.unwrap(),
        ProviderRouter::new().with(provider.clone()),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (InvocationPolicy::default(), EngineSettings::default()),
    )
    .await
    .unwrap();
    Fixture {
        built,
        agent,
        provider,
    }
}

impl Fixture {
    async fn root_with_prompt(&self, prompt: &str) -> SessionId {
        let engine = self.built.engine();
        let root = engine
            .create(CreateSession {
                parent: None,
                agent: self.agent.name.clone(),
                model: self.agent.model.clone(),
                workdir: self.agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        engine.admit_user_prompt(root, prompt.into()).await.unwrap();
        root
    }

    async fn title(&self, session: SessionId) -> String {
        let engine = self.built.engine();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(title) = engine.read_projection(session).await.unwrap().session.title {
                    return title;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session is titled")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_model_turn_titles_the_root_through_the_host_runtime() {
    let mut fx = fixture().await;
    let root = fx.root_with_prompt("Widget audit").await;

    fx.built
        .engine()
        .run_turn(root, &fx.agent, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(fx.title(root).await, "Widget audit");
    // The call ran from the bundle's own runtime, polled on the host's.
    assert_eq!(
        *fx.provider.title_calls.lock().unwrap(),
        [Handle::current().id()]
    );
    fx.built.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_appended_events_reach_event_hooks() {
    let mut fx = fixture().await;
    let appended = fx.root_with_prompt("Appended through the host").await;
    let batched = fx.root_with_prompt("Batched through the host").await;
    let started = |session| Event::MessageStarted {
        session,
        message: MessageId::new(),
        role: Role::Assistant,
        agent: Some(fx.agent.name.clone()),
        model: Some(fx.agent.model.clone()),
    };
    let host = fx.built.host_runtime();

    host.session_store()
        .append_events(appended, None, vec![started(appended)])
        .await
        .unwrap();
    host.session_store()
        .append_batch(hya_runtime_abi::AppendBatch {
            events: vec![(batched, started(batched))],
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(fx.title(appended).await, "Appended through the host");
    assert_eq!(fx.title(batched).await, "Batched through the host");
    fx.built.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_call_options_resolve_hya_title_from_another_runtime() {
    let mut fx = fixture().await;
    let root = fx.root_with_prompt("options").await;
    let host = fx.built.host_runtime();

    let (title, missing) = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let catalog = host.catalog_reader();
                (
                    catalog
                        .agent_call_options(root, &AgentName::new("hya-title"))
                        .await
                        .unwrap(),
                    catalog
                        .agent_call_options(root, &AgentName::new("missing-agent"))
                        .await
                        .unwrap(),
                )
            })
    })
    .join()
    .unwrap();

    let title = title.expect("hya-title resolves");
    assert!(
        title
            .system
            .as_deref()
            .is_some_and(|system| system.contains(TITLE_MARKER)),
        "{title:?}"
    );
    assert_eq!((title.model, title.reasoning), (None, None));
    assert!(missing.is_none());
    fx.built.shutdown().await.unwrap();
}
