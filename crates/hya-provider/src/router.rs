//! Ordered [`Provider`] routes with first-match resolution.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use hya_proto::{Message, MessageId, ModelRef, SessionId};

use crate::{
    CompactedWindow, CompletionRequest, EventStream, Provider, ProviderCatalogSnapshot,
    ProviderError, ProviderModel,
};

/// Multiplexes providers; the first matching route is selected in registration order.
#[derive(Default, Clone)]
pub struct ProviderRouter {
    providers: Vec<Arc<dyn Provider>>,
    catalog_snapshot: Option<Arc<ProviderCatalogSnapshot>>,
    routes: Arc<OnceLock<RouteIndex>>,
    discovered: Arc<RwLock<RouteIndex>>,
}

type RouteIndex = HashMap<String, Option<Arc<ResolvedRoute>>>;

/// A model route resolved against one provider publication.
pub struct ResolvedRoute {
    provider: Arc<dyn Provider>,
    caps: crate::Capabilities,
    tool_images: bool,
    replay: crate::ReasoningReplayPolicy,
    reasoning_default: Option<crate::ReasoningEffort>,
}

impl ProviderRouter {
    /// Empty router (no routes claim any model).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no providers are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Borrow registered routes in registration order.
    #[must_use]
    pub fn providers(&self) -> &[Arc<dyn Provider>] {
        &self.providers
    }

    /// Append a provider route (registration order = resolve priority).
    #[must_use]
    pub fn with(mut self, provider: Arc<dyn Provider>) -> Self {
        self.providers.push(provider);
        self.routes = Arc::default();
        self.discovered = Arc::default();
        self
    }

    /// Attach the finalized startup snapshot used by engine and API consumers.
    #[must_use]
    pub fn with_catalog_snapshot(mut self, snapshot: Arc<ProviderCatalogSnapshot>) -> Self {
        self.catalog_snapshot = Some(snapshot);
        self.route_index();
        self
    }

    /// Borrow the finalized snapshot when one has been attached.
    #[must_use]
    pub fn catalog_snapshot(&self) -> Option<&ProviderCatalogSnapshot> {
        self.catalog_snapshot.as_deref()
    }
    /// Clone the shared snapshot handle without cloning its rows.
    #[must_use]
    pub fn catalog_snapshot_arc(&self) -> Option<Arc<ProviderCatalogSnapshot>> {
        self.catalog_snapshot.clone()
    }

    fn find_route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
        self.providers.iter().find_map(|provider| {
            let caps = provider.capabilities(model)?;
            Some(Arc::new(ResolvedRoute {
                tool_images: provider.sends_tool_images(&caps),
                replay: provider.reasoning_replay_policy(),
                reasoning_default: provider.reasoning_default(model),
                provider: Arc::clone(provider),
                caps,
            }))
        })
    }

    fn route_index(&self) -> &RouteIndex {
        self.routes.get_or_init(|| {
            let mut index = HashMap::new();
            for model in self
                .providers
                .iter()
                .flat_map(|provider| provider.catalog())
            {
                for id in [
                    model.model_id.clone(),
                    format!("{}/{}", model.provider_id, model.model_id),
                ] {
                    if let std::collections::hash_map::Entry::Vacant(entry) = index.entry(id) {
                        let route = self.find_route(&ModelRef::new(entry.key()));
                        entry.insert(route);
                    }
                }
            }
            index
        })
    }

    /// Retain a model route and its metadata without further router lookups.
    #[must_use]
    pub fn route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
        if let Some(route) = self.route_index().get(model.as_str()) {
            return route.clone();
        }
        // Variants and custom providers can claim models outside the catalog.
        // Memoize both outcomes without copying the immutable catalog index.
        if let Some(route) = self
            .discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(model.as_str())
        {
            return route.clone();
        }
        let route = self.find_route(model);
        let mut discovered = self
            .discovered
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        discovered
            .entry(model.as_str().to_owned())
            .or_insert(route)
            .clone()
    }

    /// First provider whose `capabilities(model)` is `Some`.
    #[must_use]
    pub fn resolve(&self, model: &ModelRef) -> Option<Arc<dyn Provider>> {
        self.route(model).map(|route| Arc::clone(&route.provider))
    }

    /// Capabilities advertised by the route that claims `model`.
    #[must_use]
    pub fn capabilities(&self, model: &ModelRef) -> Option<crate::Capabilities> {
        self.route(model).map(|route| route.caps.clone())
    }

    /// Whether the first route claiming `model` encodes tool-result images.
    #[must_use]
    pub fn sends_tool_images(&self, model: &ModelRef) -> bool {
        self.route(model).is_some_and(|route| route.tool_images)
    }

    /// Reasoning parts replayed by the first route claiming `model`.
    #[must_use]
    pub fn reasoning_replay_policy(&self, model: &ModelRef) -> crate::ReasoningReplayPolicy {
        self.route(model)
            .map_or(crate::ReasoningReplayPolicy::None, |route| route.replay)
    }

    /// Return the reasoning default from the first provider that claims `model`.
    #[must_use]
    pub fn reasoning_default(&self, model: &ModelRef) -> Option<crate::ReasoningEffort> {
        self.route(model).and_then(|route| route.reasoning_default)
    }

    /// Return support for an effort from the first provider claiming `model`.
    #[must_use]
    pub fn supports_reasoning_effort(
        &self,
        model: &ModelRef,
        effort: crate::ReasoningEffort,
    ) -> Option<bool> {
        self.route(model)?
            .provider
            .supports_reasoning_effort(model, effort)
    }

    /// Merged catalog rows from all routes, sorted and deduped by provider+model id.
    #[must_use]
    pub fn catalog(&self) -> Vec<ProviderModel> {
        let mut models: Vec<_> = self.providers.iter().flat_map(|p| p.catalog()).collect();
        models.sort_by(|a, b| {
            a.provider_id
                .cmp(&b.provider_id)
                .then(a.model_id.cmp(&b.model_id))
        });
        models.dedup_by(|a, b| a.provider_id == b.provider_id && a.model_id == b.model_id);
        models
    }

    /// Stream through the first matching route after preflight.
    /// Errors are returned to the caller without trying another provider.
    pub async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let route = self
            .route(&req.model)
            .ok_or_else(|| ProviderError::UnknownModel(req.model.to_string()))?;
        route.stream(req, session, message).await
    }

    /// Compact via the resolved provider's `/responses/compact` when available.
    ///
    /// Returns `Ok(None)` when the route has no compact support (caller falls back).
    pub async fn compact_if_supported(
        &self,
        model: &ModelRef,
        messages: &[Message],
        system: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        let provider = self
            .resolve(model)
            .ok_or_else(|| ProviderError::UnknownModel(model.to_string()))?;
        provider.compact_responses(model, messages, system).await
    }
}

impl ResolvedRoute {
    /// Capabilities used for preflight and context accounting.
    pub fn capabilities(&self) -> &crate::Capabilities {
        &self.caps
    }
    /// Whether this route encodes tool-result images.
    pub fn sends_tool_images(&self) -> bool {
        self.tool_images
    }
    /// Reasoning parts this route replays.
    pub fn reasoning_replay_policy(&self) -> crate::ReasoningReplayPolicy {
        self.replay
    }
    /// The configured reasoning default for the model.
    pub fn reasoning_default(&self) -> Option<crate::ReasoningEffort> {
        self.reasoning_default
    }

    /// Preflight and stream a request for the model that resolved this route.
    pub async fn stream(
        &self,
        mut request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        crate::preflight(&self.caps, &request)?;
        if !self.caps.reasoning_request {
            request.reasoning = None;
        }
        self.provider.stream(request, session, message).await
    }

    /// Compact using the already resolved provider.
    pub async fn compact(
        &self,
        model: &ModelRef,
        messages: &[Message],
        system: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        self.provider
            .compact_responses(model, messages, system)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Unlisted(AtomicUsize);

    #[async_trait::async_trait]
    impl Provider for Unlisted {
        fn id(&self) -> &str {
            "unlisted"
        }

        fn capabilities(&self, model: &ModelRef) -> Option<crate::Capabilities> {
            self.0.fetch_add(1, Ordering::Relaxed);
            (model.as_str() == "unlisted/claimed").then(crate::Capabilities::default)
        }

        async fn stream(
            &self,
            _: CompletionRequest,
            _: SessionId,
            _: MessageId,
        ) -> Result<EventStream, ProviderError> {
            Err(ProviderError::UnknownModel(
                "test streams are unused".into(),
            ))
        }
    }

    #[test]
    fn memoizes_catalog_misses_and_unlisted_claims() {
        let provider = Arc::new(Unlisted(AtomicUsize::new(0)));
        let router = ProviderRouter::new().with(provider.clone());
        for _ in 0..32 {
            assert!(router.resolve(&"unlisted/claimed".into()).is_some());
            assert!(router.resolve(&"unlisted/missing".into()).is_none());
        }
        assert_eq!(provider.0.load(Ordering::Relaxed), 2);
        let next = router.clone().with(Arc::new(Unlisted(AtomicUsize::new(0))));
        assert!(next.resolve(&"unlisted/missing".into()).is_none());
        assert_eq!(provider.0.load(Ordering::Relaxed), 3);
    }
}
