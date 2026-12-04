//! Ordered [`Provider`] routes with first-match resolution.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use futures::{StreamExt as _, stream::BoxStream};
use hya_native_v3_wire::domain::{Event, Message, MessageId, ModelRef, SessionId};

use crate::{
    CompactedWindow, CompletionRequest, EventStream, Provider, ProviderCatalogSnapshot,
    ProviderError, ProviderModel,
};

#[cfg(feature = "http-client")]
use crate::HttpProvider;

/// A candidate's routing metadata and an exclusive loan of the round's
/// request buffers. HTTP encoders can read the original ABI v2 request in
/// place, including protocols supplied by native bundles.
pub struct CompletionRequestView<'a> {
    request: &'a mut CompletionRequest,
    model: &'a ModelRef,
    reasoning: Option<crate::ReasoningEffort>,
    #[cfg(feature = "http-client")]
    body_cache: Option<&'a mut crate::http::RequestBodyCache>,
}

impl<'a> CompletionRequestView<'a> {
    /// Select a model and effort without copying conversation or tools.
    pub fn new(
        request: &'a mut CompletionRequest,
        model: &'a ModelRef,
        reasoning: Option<crate::ReasoningEffort>,
    ) -> Self {
        Self {
            request,
            model,
            reasoning,
            #[cfg(feature = "http-client")]
            body_cache: None,
        }
    }

    /// Reuse prepared HTTP bodies and incremental wire segments for this turn.
    #[cfg(feature = "http-client")]
    #[must_use]
    pub fn with_body_cache(mut self, cache: &'a mut crate::http::RequestBodyCache) -> Self {
        self.body_cache = Some(cache);
        self
    }

    /// Selected candidate model.
    pub fn model(&self) -> &ModelRef {
        self.model
    }

    /// The round's shared prompt, history, tools and output budget.
    pub fn request(&self) -> &CompletionRequest {
        self.request
    }

    #[cfg(feature = "http-client")]
    pub(crate) fn into_host_parts(
        self,
    ) -> (
        &'a CompletionRequest,
        &'a ModelRef,
        Option<crate::ReasoningEffort>,
        Option<&'a mut crate::http::RequestBodyCache>,
    ) {
        (self.request, self.model, self.reasoning, self.body_cache)
    }

    #[cfg(feature = "http-client")]
    pub(crate) fn encode<T>(
        self,
        encode: impl FnOnce(&mut CompletionRequest, Option<&mut crate::http::RequestBodyCache>) -> T,
    ) -> T {
        let request = self.request;
        let model = std::mem::replace(&mut request.model, self.model.clone());
        let reasoning = std::mem::replace(&mut request.reasoning, self.reasoning);
        let max_output_tokens = request.max_output_tokens;
        let headers = std::mem::take(&mut request.headers);
        request.headers.clone_from(&headers);
        let result = encode(request, self.body_cache);
        request.model = model;
        request.reasoning = reasoning;
        request.max_output_tokens = max_output_tokens;
        request.headers = headers;
        result
    }
}

/// Canonical events produced together by one upstream read.
pub type BatchEventStream = BoxStream<'static, Result<Vec<Event>, ProviderError>>;

#[cfg(feature = "http-client")]
pub(crate) fn flatten_batches(stream: BatchEventStream) -> EventStream {
    use futures::{future::Either, stream::iter};
    Box::pin(stream.flat_map(|item| match item {
        Ok(events) => Either::Left(iter(events.into_iter().map(Ok))),
        Err(error) => Either::Right(iter(std::iter::once(Err(error)))),
    }))
}

/// Multiplexes providers; the first matching route is selected in registration order.
#[derive(Default, Clone)]
pub struct ProviderRouter {
    providers: Vec<Arc<dyn Provider>>,
    #[cfg(feature = "http-client")]
    http: HashMap<usize, Arc<HttpProvider>>,
    catalog_snapshot: Option<Arc<ProviderCatalogSnapshot>>,
    routes: Arc<OnceLock<RouteIndex>>,
    discovered: Arc<RwLock<RouteIndex>>,
}

type RouteIndex = HashMap<String, Option<Arc<ResolvedRoute>>>;

/// A model route resolved against one provider publication.
pub struct ResolvedRoute {
    provider: Arc<dyn Provider>,
    #[cfg(feature = "http-client")]
    http: Option<Arc<HttpProvider>>,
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

    /// Append an HTTP route with its host-side batch entry point.
    #[cfg(feature = "http-client")]
    #[must_use]
    pub fn with_http(mut self, provider: Arc<HttpProvider>) -> Self {
        self.http
            .insert(self.providers.len(), Arc::clone(&provider));
        self.with(provider)
    }

    /// Remove routes that no longer belong to the catalog, keeping batch dispatch.
    pub fn retain(&mut self, mut keep: impl FnMut(&dyn Provider) -> bool) {
        #[cfg(feature = "http-client")]
        let mut http = std::mem::take(&mut self.http);
        for (_index, provider) in std::mem::take(&mut self.providers).into_iter().enumerate() {
            if keep(provider.as_ref()) {
                #[cfg(feature = "http-client")]
                if let Some(route) = http.remove(&_index) {
                    self.http.insert(self.providers.len(), route);
                }
                self.providers.push(provider);
            }
        }
        self.catalog_snapshot = None;
        self.routes = Arc::default();
        self.discovered = Arc::default();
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
        self.providers
            .iter()
            .enumerate()
            .find_map(|(_index, provider)| {
                let caps = provider.capabilities(model)?;
                Some(Arc::new(ResolvedRoute {
                    tool_images: provider.sends_tool_images(&caps),
                    replay: provider.reasoning_replay_policy(),
                    reasoning_default: provider.reasoning_default(model),
                    provider: Arc::clone(provider),
                    #[cfg(feature = "http-client")]
                    http: self.http.get(&_index).cloned(),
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

    /// Resolve the first matching model route and stream canonical event batches.
    pub async fn stream_batches(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let route = self
            .route(&req.model)
            .ok_or_else(|| ProviderError::UnknownModel(req.model.to_string()))?;
        route.stream_batches(req, session, message).await
    }

    /// Resolve the first matching model route and stream a borrowed request.
    pub async fn stream_view(
        &self,
        request: CompletionRequestView<'_>,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let route = self
            .route(request.model())
            .ok_or_else(|| ProviderError::UnknownModel(request.model().to_string()))?;
        route.stream_view(request, session, message).await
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
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let request = self.prepare(request)?;
        self.provider.stream(request, session, message).await
    }

    /// Preflight and stream per-read batches for HTTP or singleton batches for other providers.
    pub async fn stream_batches(
        &self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let request = self.prepare(request)?;
        #[cfg(feature = "http-client")]
        if let Some(http) = &self.http {
            return http.stream_batches(request, session, message).await;
        }
        let events = self.provider.stream(request, session, message).await?;
        Ok(Box::pin(events.map(|item| item.map(|event| vec![event]))))
    }

    /// Preflight a candidate and lend its buffers to the HTTP encoder.
    pub async fn stream_view(
        &self,
        mut view: CompletionRequestView<'_>,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        crate::preflight(&self.caps, view.request)?;
        if !self.caps.reasoning_request {
            view.reasoning = None;
        }
        #[cfg(feature = "http-client")]
        if let Some(http) = &self.http {
            return http.stream_view(view, session, message).await;
        }
        let mut request = view.request.clone();
        request.model.clone_from(view.model);
        request.reasoning = view.reasoning;
        let events = self.provider.stream(request, session, message).await?;
        Ok(Box::pin(events.map(|item| item.map(|event| vec![event]))))
    }

    fn prepare(&self, mut request: CompletionRequest) -> Result<CompletionRequest, ProviderError> {
        crate::preflight(&self.caps, &request)?;
        if !self.caps.reasoning_request {
            request.reasoning = None;
        }
        Ok(request)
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
