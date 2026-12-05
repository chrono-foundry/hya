use std::sync::{Arc, Mutex, Weak};

use hya_native_v3_wire::domain::{FinishReason, MessageId, ModelRef, SessionId};
use hya_provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderCatalogSnapshot, ProviderError,
    ProviderRouter,
};
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::{PermissionPlane, PermissionRules};

use super::{RequestLineage, SessionEngine};
use crate::engine::EventBus;
use futures::future::BoxFuture;

struct PublishingProvider {
    engine: Mutex<Option<Weak<SessionEngine>>>,
    current: FakeProvider,
    replacement: Arc<ProviderRouter>,
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl Provider for PublishingProvider {
    fn id(&self) -> &str {
        "publishing"
    }

    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        // The first capabilities read is the engine's request preflight.
        // Publish inside it so stream open sees any accidental second read.
        let engine = self
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(engine) = engine.and_then(|engine| engine.upgrade()) {
            let catalog = ProviderCatalogSnapshot::build(Vec::new(), Vec::new(), None);
            engine.publish_provider_catalog(Arc::clone(&self.replacement), Arc::new(catalog));
        }
        self.current.capabilities(model)
    }

    fn stream<'life0, 'async_trait>(
        &'life0 self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> BoxFuture<'async_trait, Result<EventStream, ProviderError>>
    where
        'life0: 'async_trait,
    {
        self.stream_body(request, session, message)
    }
}

impl PublishingProvider {
    fn stream_body<'a>(
        &'a self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> BoxFuture<'a, Result<EventStream, ProviderError>> {
        Box::pin(async move { self.current.stream(request, session, message).await })
    }
}

#[tokio::test]
async fn publish_during_preflight_uses_checked_router() -> Result<(), Box<dyn std::error::Error>> {
    let replacement = Arc::new(FakeProvider::scripted(vec![FakeStep::Finish(
        FinishReason::Stop,
    )]));
    let original = Arc::new(PublishingProvider {
        engine: Mutex::new(None),
        current: FakeProvider::scripted(vec![FakeStep::Finish(FinishReason::Stop)]),
        replacement: Arc::new(ProviderRouter::new().with(replacement.clone())),
    });
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await?,
        Arc::new(ProviderRouter::new().with(original.clone())),
        crate::engine::test_support::runtime(hya_tool::ToolRegistry::default()),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    ));
    *original
        .engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(&engine));
    let mut request = CompletionRequest {
        model: ModelRef::new("fake/model"),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        reasoning: None,
        headers: Default::default(),
    };
    let (stream, _) = engine
        .stream_with_model_fallback(
            &mut super::hooks::OpenRequest {
                routes: &mut super::TurnRoutes::new(engine.provider_router()),
                request: &mut request,
                body_cache: &mut Default::default(),
                tokens: &mut Default::default(),
                session: SessionId::new(),
                message: MessageId::new(),
            },
            RequestLineage {
                agent: "hya-main",
                root_session_cache: &mut None,
            },
        )
        .await?;
    drop(stream);
    assert_eq!(
        original.current.requests().len(),
        1,
        "preflight and open must use one router"
    );
    assert!(replacement.requests().is_empty());
    Ok(())
}

#[test]
fn turn_reuses_route_metadata_until_provider_publication_changes() {
    use super::TurnRoutes;

    let model = ModelRef::new("fake/uncatalogued");
    let original = ProviderRouter::new().with(Arc::new(FakeProvider::scripted(Vec::new())));
    let resolved = original
        .route(&model)
        .expect("fake provider claims the model");
    let empty = Arc::new(ProviderRouter::new());
    let mut routes = TurnRoutes::new(empty.clone());
    // The retained route must take precedence over a router lookup.
    routes
        .resolved
        .insert(model.clone(), Some(resolved.clone()));
    assert!(!routes.update(empty));
    assert!(Arc::ptr_eq(
        &routes.resolve(&model).expect("cached route"),
        &resolved
    ));
    assert!(routes.update(Arc::new(ProviderRouter::new())));
    assert!(routes.resolve(&model).is_none());
    assert!(routes.update(Arc::new(original)));
    assert!(routes.resolve(&model).is_some());
}
