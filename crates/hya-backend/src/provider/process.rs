//! Multi-language process model providers over JSON-RPC 2.0 stdio.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream;
use hya_native_v3_wire::domain::{Event, MessageId, ModelRef, SessionId};
use secrecy::ExposeSecret as _;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::plugin::messages::{
    ProviderAuthWire, ProviderCatalogErrorKindWire, ProviderCredentialWire,
    ProviderDiscoveredModelWire, ProviderKindInfo, ProviderModelsErrorWire, ProviderModelsParams,
    ProviderStreamStartParams, ProviderWireError, ProviderWireErrorKind, ReasoningReplayWire,
};
use crate::plugin::{PluginConn, PluginError, ProviderStreamFrame, ProviderStreamHandle};
use crate::provider::http::{
    AuthRefresher, CredentialResolver, ModelLimitOverride, ModelMetadata, RetryConfig, retry_delay,
};
use crate::provider::router::BatchEventStream;
use crate::provider::{
    AuthPresence, Capabilities, CatalogFailure, CompletionRequest, Decoder, DiscoveredModel,
    EventStream, ModelCatalogSource, ModelCompat, ModelCost, Protocol, Provider,
    ProviderDiscoveryOutcome, ProviderError, ProviderModel, ReasoningEffort, ReasoningReplayPolicy,
    RouteCredential,
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_STREAM_START_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[must_use]
pub fn replay_policy_from_wire(wire: ReasoningReplayWire) -> ReasoningReplayPolicy {
    match wire {
        ReasoningReplayWire::None => ReasoningReplayPolicy::None,
        ReasoningReplayWire::ProviderData => ReasoningReplayPolicy::ProviderData,
        ReasoningReplayWire::SignedCurrentTurn => ReasoningReplayPolicy::SignedCurrentTurn,
        ReasoningReplayWire::ReasoningContent => ReasoningReplayPolicy::ReasoningContent,
        ReasoningReplayWire::GoogleThought => ReasoningReplayPolicy::GoogleThought,
    }
}

pub struct ProcessProviderKind {
    conn: Arc<PluginConn>,
    _owner: Option<Arc<dyn Any + Send + Sync>>,
    info: ProviderKindInfo,
    replay: ReasoningReplayPolicy,
}

impl ProcessProviderKind {
    #[must_use]
    pub fn new(conn: Arc<PluginConn>, info: ProviderKindInfo) -> Self {
        let replay = replay_policy_from_wire(info.reasoning_replay);
        Self {
            conn,
            _owner: None,
            info,
            replay,
        }
    }

    #[must_use]
    pub fn with_owner(mut self, owner: Arc<dyn Any + Send + Sync>) -> Self {
        self._owner = Some(owner);
        self
    }

    #[must_use]
    pub fn kind(&self) -> &str {
        &self.info.kind
    }

    #[must_use]
    pub fn aliases(&self) -> &[String] {
        &self.info.aliases
    }

    #[must_use]
    pub fn info(&self) -> &ProviderKindInfo {
        &self.info
    }

    #[must_use]
    pub fn reasoning_variant_labels(&self) -> &[String] {
        &self.info.reasoning_variant_labels
    }

    #[must_use]
    pub fn supports_subscription_auth(&self) -> bool {
        self.info.supports_subscription_auth
    }

    #[must_use]
    pub fn protocol_facts(self: &Arc<Self>) -> Arc<dyn Protocol> {
        Arc::new(ProcessFacts(Arc::clone(self)))
    }

    pub async fn discover(
        &self,
        provider_id: &str,
        route_kind: Option<&str>,
        base_url: &str,
        credential: Option<RouteCredential>,
        headers: &BTreeMap<String, String>,
    ) -> ProviderDiscoveryOutcome {
        let params = ProviderModelsParams {
            kind: route_kind.unwrap_or(self.kind()).to_owned(),
            provider_id: provider_id.to_owned(),
            base_url: base_url.trim_end_matches('/').to_owned(),
            credential: credential.filter(|c| !c.token().is_empty()).map(|c| {
                ProviderCredentialWire {
                    token: c.token().to_owned(),
                    account_id: c.account_id,
                }
            }),
            headers: headers.clone(),
        };
        let res = match self
            .conn
            .call_provider_models(params, DISCOVERY_TIMEOUT)
            .await
        {
            Ok(res) => res,
            Err(PluginError::Timeout { .. }) => {
                return ProviderDiscoveryOutcome::Failed {
                    error: CatalogFailure::Timeout,
                };
            }
            Err(_) => {
                return ProviderDiscoveryOutcome::Failed {
                    error: CatalogFailure::Transport,
                };
            }
        };
        match res.auth {
            ProviderAuthWire::AuthRequired => return ProviderDiscoveryOutcome::AuthRequired,
            ProviderAuthWire::AuthRejected => return ProviderDiscoveryOutcome::AuthRejected,
            ProviderAuthWire::Credentialed | ProviderAuthWire::Unauthenticated => {}
        }
        if let Some(err) = res.error {
            return ProviderDiscoveryOutcome::Failed {
                error: map_catalog_error(err),
            };
        }
        let auth = match res.auth {
            ProviderAuthWire::Credentialed => AuthPresence::Credentialed,
            ProviderAuthWire::Unauthenticated
            | ProviderAuthWire::AuthRequired
            | ProviderAuthWire::AuthRejected => AuthPresence::Unauthenticated,
        };
        let models: Vec<DiscoveredModel> = res
            .models
            .into_iter()
            .filter(|m| !m.id.trim().is_empty())
            .map(map_discovered_model)
            .collect();
        if models.is_empty() {
            ProviderDiscoveryOutcome::Empty { auth }
        } else {
            ProviderDiscoveryOutcome::Discovered { models, auth }
        }
    }
}

struct ProcessFacts(Arc<ProcessProviderKind>);
struct ProcessFactsOnlyDecoder;

fn facts_only_err() -> ProviderError {
    ProviderError::Decode("process provider requires ProcessProvider transport".into())
}

impl Protocol for ProcessFacts {
    fn kind(&self) -> &str {
        &self.0.info.kind
    }
    fn description(&self) -> &str {
        &self.0.info.description
    }
    fn min_output_tokens(&self) -> u32 {
        self.0.info.min_output_tokens.max(1)
    }
    fn supports_prompt_cache(&self) -> bool {
        self.0.info.prompt_cache
    }
    fn supports_tool_images(&self) -> bool {
        self.0.info.tool_images
    }
    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        self.0.replay
    }
    fn models_url(&self, _: &str) -> Result<String, CatalogFailure> {
        Err(CatalogFailure::Schema)
    }
    fn encode(&self, _: &CompletionRequest) -> Result<serde_json::Value, ProviderError> {
        Err(facts_only_err())
    }
    fn decoder(&self, _: SessionId, _: MessageId, _: Option<ReasoningEffort>) -> Box<dyn Decoder> {
        Box::new(ProcessFactsOnlyDecoder)
    }
}

impl Decoder for ProcessFactsOnlyDecoder {
    fn push(&mut self, _: &str) -> Result<Vec<Event>, ProviderError> {
        Err(facts_only_err())
    }
    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        Err(facts_only_err())
    }
}

#[derive(Default)]
struct ProcessRouteModel {
    served: bool,
    metadata: ModelMetadata,
    reasoning_variants: Option<Vec<String>>,
    reasoning_default: Option<ReasoningEffort>,
    limit: Option<ModelLimitOverride>,
    reasoning_declared: Option<bool>,
    image_input: Option<bool>,
    display_name: Option<String>,
    source: Option<ModelCatalogSource>,
}

pub struct ProcessProvider {
    id: String,
    kind: Arc<ProcessProviderKind>,
    route_kind: String,
    base_url: String,
    credential: Option<RouteCredential>,
    credential_resolver: Option<CredentialResolver>,
    auth_refresher: Option<AuthRefresher>,
    response_header_timeout: Duration,
    stream_idle_timeout: Duration,
    retry: RetryConfig,
    models: HashMap<String, ProcessRouteModel>,
    has_reasoning_variants: bool,
    prompt_caching: bool,
    caps: Capabilities,
    catalog_source: ModelCatalogSource,
}

macro_rules! process_setters {
    (opt { $($fn:ident -> $field:ident : $ty:ty;)* } val { $($vfn:ident -> $vfield:ident : $vty:ty;)* } map { $($mfn:ident -> $mfield:ident : $mty:ty;)* }) => {
        $(#[must_use] pub fn $fn(mut self, v: $ty) -> Self { self.$field = Some(v); self })*
        $(#[must_use] pub fn $vfn(mut self, v: $vty) -> Self { self.$vfield = v; self })*
        $(#[must_use] pub fn $mfn(self, i: impl IntoIterator<Item = (String, $mty)>) -> Self { self.set_m(i, |r, v| r.$mfield = v) })*
    };
}

impl ProcessProvider {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        kind: Arc<ProcessProviderKind>,
        route_kind: Option<&str>,
        base_url: &str,
        credential: Option<RouteCredential>,
        models: impl IntoIterator<Item = String>,
    ) -> Self {
        let prompt_caching = kind.info.prompt_cache;
        Self {
            id: id.into(),
            route_kind: route_kind.unwrap_or(kind.kind()).to_owned(),
            kind,
            base_url: base_url.trim_end_matches('/').to_owned(),
            credential: credential.filter(|c| !c.token().is_empty()),
            credential_resolver: None,
            auth_refresher: None,
            response_header_timeout: DEFAULT_STREAM_START_TIMEOUT,
            stream_idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT,
            retry: RetryConfig::default(),
            models: models
                .into_iter()
                .map(|m| {
                    (
                        m,
                        ProcessRouteModel {
                            served: true,
                            ..ProcessRouteModel::default()
                        },
                    )
                })
                .collect(),
            has_reasoning_variants: false,
            prompt_caching,
            caps: Capabilities {
                streaming_tool_calls: true,
                usage_reporting: true,
                reasoning_request: true,
                prompt_caching,
                max_context: 200_000,
                max_output: 0,
                ..Capabilities::default()
            },
            catalog_source: ModelCatalogSource::Configured,
        }
    }

    process_setters! {
        opt {
            with_credential_resolver -> credential_resolver: CredentialResolver;
            with_auth_refresher -> auth_refresher: AuthRefresher;
        }
        val {
            with_catalog_source -> catalog_source: ModelCatalogSource;
            with_response_header_timeout -> response_header_timeout: Duration;
            with_idle_timeout -> stream_idle_timeout: Duration;
        }
        map {
            with_model_reasoning_declared -> reasoning_declared: bool;
            with_model_limits -> limit: ModelLimitOverride;
            with_model_image_input -> image_input: bool;
            with_model_sources -> source: ModelCatalogSource;
        }
    }

    #[must_use]
    pub fn with_retry(mut self, v: RetryConfig) -> Self {
        self.retry = v.normalized();
        self
    }

    #[must_use]
    pub fn with_prompt_cache(mut self, enabled: bool) -> Self {
        self.prompt_caching = enabled && self.kind.info.prompt_cache;
        self.caps.prompt_caching = self.prompt_caching;
        self
    }

    #[must_use]
    pub fn with_model_metadata(
        mut self,
        entries: impl IntoIterator<Item = (String, ModelMetadata)>,
    ) -> Self {
        for (id, m) in entries {
            self.models.entry(id).or_default().metadata = m;
        }
        self
    }

    #[must_use]
    pub fn with_model_reasoning_variants(
        self,
        i: impl IntoIterator<Item = (String, Vec<String>)>,
    ) -> Self {
        let mut any = false;
        let mut me = self.set_m(i, |r, v| {
            any |= v.is_some();
            r.reasoning_variants = v;
        });
        me.has_reasoning_variants = any;
        me
    }

    #[must_use]
    pub fn with_model_reasoning_defaults(
        self,
        i: impl IntoIterator<Item = (String, Option<ReasoningEffort>)>,
    ) -> Self {
        self.set_m(
            i.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))),
            |r, v| r.reasoning_default = v,
        )
    }

    #[must_use]
    pub fn with_model_display_names(self, i: impl IntoIterator<Item = (String, String)>) -> Self {
        self.set_m(
            i.into_iter().filter(|(_, v)| !v.trim().is_empty()),
            |r, v| r.display_name = v,
        )
    }

    fn set_m<T>(
        mut self,
        items: impl IntoIterator<Item = (String, T)>,
        mut f: impl FnMut(&mut ProcessRouteModel, Option<T>),
    ) -> Self {
        for r in self.models.values_mut() {
            f(r, None);
        }
        for (id, v) in items {
            f(self.models.entry(id).or_default(), Some(v));
        }
        self
    }

    #[must_use]
    pub fn kind(&self) -> &str {
        self.kind.kind()
    }

    fn served_model_name<'a>(&'a self, model: &'a ModelRef) -> Option<&'a str> {
        let base = match model.as_str().rsplit_once('#') {
            Some((h, v)) if !v.is_empty() => h,
            _ => model.as_str(),
        };
        if self.models.get(base).is_some_and(|r| r.served) {
            return Some(base);
        }
        base.split_once('/').and_then(|(p, m)| {
            (p == self.id && self.models.get(m).is_some_and(|r| r.served)).then_some(m)
        })
    }

    fn caps_for_model(&self, row: Option<&ProcessRouteModel>) -> Capabilities {
        let mut c = self.caps.clone();
        if let Some(r) = row {
            if let Some(l) = &r.limit {
                if l.context > 0 {
                    c.max_context = l.context;
                }
                c.max_output = l.output;
            }
            c.cost = r.metadata.cost;
            c.modalities_input.clone_from(&r.metadata.modalities_input);
            c.modalities_output
                .clone_from(&r.metadata.modalities_output);
            if let Some(t) = r.metadata.tools {
                c.streaming_tool_calls = t;
            }
            if let Some(pc) = r.metadata.prompt_cache {
                c.prompt_caching = pc;
            }
            if let Some(img) = r.image_input {
                c.image_input = Some(img);
            }
        }
        if self.has_reasoning_variants || row.is_some_and(|r| r.reasoning_default.is_some()) {
            c.reasoning_request = true;
        }
        c
    }

    fn resolve_model(
        &self,
        model: &ModelRef,
        max_out: Option<u32>,
    ) -> (
        Option<&ProcessRouteModel>,
        ModelRef,
        Option<u32>,
        Option<u32>,
        bool,
    ) {
        let served = self.served_model_name(model);
        let row = served.and_then(|id| self.models.get(id));
        let caps = row.map(|r| self.caps_for_model(Some(r)));
        let limit = caps.as_ref().map(|c| c.max_output).filter(|n| *n > 0);
        let capped = limit.map_or(max_out, |l| Some(max_out.map_or(l, |m| m.min(l))));
        let images = caps.is_some_and(|c| self.sends_tool_images(&c));
        (
            row,
            served.map_or_else(|| model.clone(), ModelRef::new),
            limit,
            capped,
            images,
        )
    }

    fn apply_compat(
        &self,
        model: &ModelRef,
        headers: &mut BTreeMap<String, String>,
        row: Option<&ProcessRouteModel>,
    ) -> ModelCompat {
        let Some(row) = row else {
            return ModelCompat::default();
        };
        let reg = crate::provider::registry::embedded_registry();
        let mut compat = reg
            .get(self.kind.kind(), model.as_str())
            .or_else(|| reg.get("deepseek", model.as_str()))
            .map_or_else(ModelCompat::default, |m| m.compat.clone());
        compat.overlay(&row.metadata.compat);
        let orig = std::mem::take(headers);
        *headers = compat.headers.clone();
        headers.extend(orig);
        compat.headers.clear();
        compat
    }

    async fn active_credential(&self) -> Result<Option<RouteCredential>, ProviderError> {
        if let Some(resolver) = &self.credential_resolver {
            return resolver().await.map(|(cred, _)| cred);
        }
        Ok(self.credential.clone())
    }

    pub async fn stream_batches(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let (row, served_model, output_limit, max_output_tokens, images) =
            self.resolve_model(&req.model, req.max_output_tokens);
        let mut headers = req.headers.clone();
        let compat = self.apply_compat(&served_model, &mut headers, row);
        let compat_json =
            serde_json::to_value(&compat).map_err(|e| ProviderError::Http(e.to_string()))?;
        let prompt_cache = row
            .and_then(|r| r.metadata.prompt_cache)
            .unwrap_or(self.prompt_caching);
        let reasoning_effort = req.reasoning.map(|e| e.as_str().to_owned());

        let max_attempts = self.retry.max_attempts.max(1);
        let started = Instant::now();
        let mut auth_recovered = false;

        for attempt in 0..max_attempts {
            let cred = self.active_credential().await?;
            let attempted = cred.as_ref().map(|c| c.token.clone());
            let wire_cred =
                cred.filter(|c| !c.token().is_empty())
                    .map(|c| ProviderCredentialWire {
                        token: c.token().to_owned(),
                        account_id: c.account_id,
                    });
            let params = ProviderStreamStartParams {
                stream_id: Uuid::new_v4().to_string(),
                kind: self.route_kind.clone(),
                provider_id: self.id.clone(),
                base_url: self.base_url.clone(),
                credential: wire_cred,
                session,
                message,
                model: served_model.as_str().to_owned(),
                system: req.system.clone(),
                messages: req.messages.clone(),
                tools: req.tools.clone(),
                temperature: req.temperature,
                max_output_tokens,
                output_limit,
                reasoning_effort: reasoning_effort.clone(),
                images,
                prompt_cache,
                headers: headers.clone(),
                compat: compat_json.clone(),
            };

            let start_result = self
                .kind
                .conn
                .start_provider_stream(params, self.response_header_timeout)
                .await
                .map_err(|e| map_plugin_error(&self.id, e));

            let error = match start_result {
                Ok(mut handle) => {
                    match timeout(self.stream_idle_timeout, handle.recv()).await {
                        Ok(Some(ProviderStreamFrame::Events(first))) => {
                            return Ok(stream_from_handle(
                                handle,
                                first,
                                self.stream_idle_timeout,
                                self.id.clone(),
                            ));
                        }
                        Ok(Some(ProviderStreamFrame::End(None))) => {
                            return Ok(Box::pin(stream::empty()));
                        }
                        Ok(Some(ProviderStreamFrame::End(Some(wire_err)))) => {
                            map_wire_error(&self.id, wire_err)
                        }
                        Ok(Some(ProviderStreamFrame::Closed(reason))) => {
                            ProviderError::Transport(format!("provider process closed: {reason}"))
                        }
                        Ok(None) => ProviderError::Transport(
                            "provider process stream closed unexpectedly".into(),
                        ),
                        Err(_) => {
                            // Dropping `handle` emits `provider/stream_cancel`.
                            drop(handle);
                            ProviderError::Transport(format!(
                                "provider stream idle for {:#?} before first event",
                                self.stream_idle_timeout
                            ))
                        }
                    }
                }
                Err(err) => err,
            };

            if !auth_recovered
                && matches!(
                    error,
                    ProviderError::HttpStatus {
                        status: 401 | 403,
                        ..
                    }
                )
                && attempt + 1 < max_attempts
                && let Some(refresher) = &self.auth_refresher
                && let Some(stale) = attempted
            {
                match refresher(stale.clone()).await {
                    Ok(())
                        if self.active_credential().await.is_ok_and(|cur| {
                            cur.as_ref().map(RouteCredential::token)
                                != Some(stale.expose_secret().as_str())
                        }) =>
                    {
                        auth_recovered = true;
                        continue;
                    }
                    Err(e @ ProviderError::AuthExpired { .. }) => return Err(e),
                    _ => {}
                }
            }

            if attempt + 1 == max_attempts || !error.is_retryable_before_stream() {
                if attempt > 0 && error.is_retryable_before_stream() {
                    let detail = format!(
                        "after {} attempts over {:.1}s",
                        attempt + 1,
                        started.elapsed().as_secs_f64()
                    );
                    return Err(match error {
                        ProviderError::HttpStatus {
                            status,
                            message,
                            retry_after,
                        } => ProviderError::HttpStatus {
                            status,
                            message: format!("{detail}: {message}"),
                            retry_after,
                        },
                        ProviderError::Transport(m) => {
                            ProviderError::Transport(format!("{detail}: {m}"))
                        }
                        other => other,
                    });
                }
                return Err(error);
            }
            sleep(retry_delay(&error, attempt, &self.retry)).await;
        }

        Err(ProviderError::Transport(
            "provider request exhausted without a response".into(),
        ))
    }
}

#[async_trait]
impl Provider for ProcessProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
        Some(self.caps_for_model(self.models.get(self.served_model_name(m)?)))
    }

    fn sends_tool_images(&self, c: &Capabilities) -> bool {
        self.kind.info.tool_images && c.image_input != Some(false)
    }

    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        self.kind.replay
    }

    fn reasoning_default(&self, m: &ModelRef) -> Option<ReasoningEffort> {
        self.models
            .get(self.served_model_name(m)?)?
            .reasoning_default
    }

    fn supports_reasoning_effort(&self, m: &ModelRef, e: ReasoningEffort) -> Option<bool> {
        let s = self.served_model_name(m)?;
        if e == ReasoningEffort::Off {
            return Some(true);
        }
        if !self.caps.reasoning_request {
            return Some(false);
        }
        let ok = |v: &str| ReasoningEffort::parse(v) == Some(e);
        Some(
            self.models
                .get(s)
                .and_then(|r| r.reasoning_variants.as_ref())
                .map_or_else(
                    || self.kind.reasoning_variant_labels().iter().any(|v| ok(v)),
                    |vs| vs.iter().any(|v| ok(v)),
                ),
        )
    }

    fn catalog(&self) -> Vec<ProviderModel> {
        let def: Vec<String> = if self.caps.reasoning_request {
            self.kind.reasoning_variant_labels().to_vec()
        } else {
            Vec::new()
        };
        let mut rows: Vec<_> = self.models.iter().filter(|(_, r)| r.served).collect();
        rows.sort_unstable_by_key(|(id, _)| *id);
        rows.into_iter()
            .map(|(id, r)| {
                let mut capabilities = self.caps_for_model(Some(r));
                capabilities.max_context = r.limit.as_ref().map_or(0, |l| l.context);
                ProviderModel {
                    provider_id: self.id.clone(),
                    model_id: id.clone(),
                    capabilities,
                    reasoning_variants: r.reasoning_variants.clone().unwrap_or_else(|| def.clone()),
                    reasoning_default: r.reasoning_default,
                    reasoning: r.reasoning_declared,
                    display_name: r.display_name.clone(),
                    source: r.source.unwrap_or(self.catalog_source),
                }
            })
            .collect()
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.stream_batches(req, s, m)
            .await
            .map(crate::provider::router::flatten_batches)
    }
}

struct StreamState {
    handle: Option<ProviderStreamHandle>,
    first: Option<Vec<Event>>,
    idle_timeout: Duration,
    provider_id: String,
    done: bool,
}

fn stream_from_handle(
    handle: ProviderStreamHandle,
    first: Vec<Event>,
    idle_timeout: Duration,
    provider_id: String,
) -> BatchEventStream {
    let state = StreamState {
        handle: Some(handle),
        first: (!first.is_empty()).then_some(first),
        idle_timeout,
        provider_id,
        done: false,
    };
    Box::pin(stream::unfold(state, |mut st| async move {
        if st.done {
            return None;
        }
        if let Some(batch) = st.first.take() {
            return Some((Ok(batch), st));
        }
        loop {
            let handle = st.handle.as_mut()?;
            match timeout(st.idle_timeout, handle.recv()).await {
                Ok(Some(ProviderStreamFrame::Events(evs))) => {
                    if evs.is_empty() {
                        continue;
                    }
                    return Some((Ok(evs), st));
                }
                Ok(Some(ProviderStreamFrame::End(None))) => {
                    return None;
                }
                Ok(Some(ProviderStreamFrame::End(Some(wire_err)))) => {
                    st.done = true;
                    st.handle = None;
                    return Some((Err(map_wire_error(&st.provider_id, wire_err)), st));
                }
                Ok(Some(ProviderStreamFrame::Closed(reason))) => {
                    st.done = true;
                    st.handle = None;
                    return Some((
                        Err(ProviderError::StreamInterrupted(format!(
                            "provider process closed: {reason}"
                        ))),
                        st,
                    ));
                }
                Ok(None) => {
                    st.done = true;
                    st.handle = None;
                    return Some((
                        Err(ProviderError::StreamInterrupted(
                            "provider stream closed before end".into(),
                        )),
                        st,
                    ));
                }
                Err(_) => {
                    st.done = true;
                    st.handle = None; // drops handle -> sends provider/stream_cancel
                    return Some((
                        Err(ProviderError::StreamInterrupted(format!(
                            "provider stream idle for {:#?}",
                            st.idle_timeout
                        ))),
                        st,
                    ));
                }
            }
        }
    }))
}

fn map_wire_error(provider_id: &str, err: ProviderWireError) -> ProviderError {
    match err.kind {
        ProviderWireErrorKind::HttpStatus => ProviderError::HttpStatus {
            status: err.status.unwrap_or(500),
            message: err.message,
            retry_after: err.retry_after_ms.map(Duration::from_millis),
        },
        ProviderWireErrorKind::AuthExpired => ProviderError::AuthExpired {
            provider: provider_id.to_owned(),
            hint: err.message,
        },
        ProviderWireErrorKind::Transport => ProviderError::Transport(err.message),
        ProviderWireErrorKind::StreamInterrupted => ProviderError::StreamInterrupted(err.message),
        ProviderWireErrorKind::Decode => ProviderError::Decode(err.message),
        ProviderWireErrorKind::Incompatible => ProviderError::Incompatible(err.message),
        ProviderWireErrorKind::Http => ProviderError::Http(err.message),
    }
}

fn map_plugin_error(provider_id: &str, err: PluginError) -> ProviderError {
    match err {
        PluginError::Rpc {
            message,
            data: Some(data),
            ..
        } => match serde_json::from_value::<ProviderWireError>(data) {
            Ok(wire) => map_wire_error(provider_id, wire),
            Err(_) => ProviderError::Http(message),
        },
        PluginError::Rpc { message, .. } => ProviderError::Http(message),
        PluginError::Timeout { method } => {
            ProviderError::Transport(format!("provider RPC timed out: {method}"))
        }
        PluginError::Closed | PluginError::Io(_) | PluginError::Overloaded => {
            ProviderError::Transport(err.to_string())
        }
        other => ProviderError::Http(other.to_string()),
    }
}

fn map_catalog_error(err: ProviderModelsErrorWire) -> CatalogFailure {
    match err.kind {
        ProviderCatalogErrorKindWire::Transport => CatalogFailure::Transport,
        ProviderCatalogErrorKindWire::Timeout => CatalogFailure::Timeout,
        ProviderCatalogErrorKindWire::HttpStatus => CatalogFailure::HttpStatus {
            status: err.status.unwrap_or(500),
        },
        ProviderCatalogErrorKindWire::Decode => CatalogFailure::Decode,
        ProviderCatalogErrorKindWire::Schema => CatalogFailure::Schema,
        ProviderCatalogErrorKindWire::InvalidUrl => CatalogFailure::InvalidUrl,
    }
}

fn map_discovered_model(m: ProviderDiscoveredModelWire) -> DiscoveredModel {
    DiscoveredModel {
        id: m.id,
        reasoning_default: m.reasoning_default,
        reasoning_variants: m.reasoning_variants,
        display_name: m.display_name,
        context_limit: m.context_limit,
        output_limit: m.output_limit,
        tools: m.tools,
        image_input: m.image_input,
        cost: m.cost.map(|c| ModelCost {
            input: c.input,
            output: c.output,
            cache_read: c.cache_read,
            cache_write: c.cache_write,
        }),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use futures::StreamExt as _;
    use hya_native_v3_wire::domain::{
        Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, SessionId, TokenUsage,
    };
    use serde_json::json;

    use crate::app::installed_bundle_refresh::ActiveBundles;
    use crate::app::provider_kinds::load_from_active;
    use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};
    use crate::provider::{
        AuthPresence, CompletionRequest, ProviderDiscoveryOutcome, ReasoningEffort,
        ReasoningReplayPolicy, RouteCredential,
    };

    const MOCK_PROVIDER_PY: &str = r#"
import json, os, sys, threading, time

attempts = {}
cancelled = set()

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        assert os.environ.get("CLAUDE_CODE_OAUTH_TOKEN") == "fixture-token"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocol_version": 1,
                "plugin": {"id": "mock-prov", "version": "0.1.0", "kind": "bun"},
                "hooks": [],
                "tools": [],
                "providers": [{
                    "kind": "mock-proc",
                    "aliases": ["claude-sdk"],
                    "description": "Mock process provider",
                    "min_output_tokens": 16,
                    "prompt_cache": True,
                    "tool_images": True,
                    "reasoning_replay": "signed_current_turn",
                    "reasoning_variant_labels": ["low", "medium", "high"],
                    "supports_subscription_auth": True
                }]
            }
        })
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        break
    elif method == "provider/models":
        cred = params.get("credential")
        if cred:
            assert params["kind"] == "claude-sdk"
        hdrs = params.get("headers") or {}
        if hdrs.get("x-test-mode") == "auth_required":
            send({"jsonrpc": "2.0", "id": req_id, "result": {"auth": "auth_required", "models": []}})
        elif cred is None:
            # Subscription auth mode (no API key!)
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "auth": "credentialed",
                    "models": [{
                        "id": "claude-sub-1",
                        "display_name": "Claude Sub 1",
                        "reasoning_default": "medium",
                        "reasoning_variants": ["low", "medium", "high"],
                        "context_limit": 200000,
                        "output_limit": 16384,
                        "tools": True,
                        "image_input": True,
                        "cost": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75}
                    }]
                }
            })
        elif cred.get("token") == "sk-good":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "auth": "credentialed",
                    "models": [{
                        "id": "claude-api-1",
                        "display_name": "Claude API 1",
                        "context_limit": 200000,
                        "output_limit": 8192
                    }]
                }
            })
        else:
            send({"jsonrpc": "2.0", "id": req_id, "result": {"auth": "auth_rejected", "models": []}})
    elif method == "provider/stream_cancel":
        sid = params.get("stream_id")
        cancelled.add(sid)
        marker = os.environ.get("CLAUDE_CONFIG_DIR")
        if marker:
            with open(os.path.join(marker, "cancelled.txt"), "w") as f:
                f.write(sid)
    elif method == "provider/stream_start":
        sid = params["stream_id"]
        assert params["kind"] == "claude-sdk" and params["credential"]["token"] == "sk-good"
        sess = params["session"]
        msg_id = params["message"]
        model = params["model"]
        hdrs = params.get("headers") or {}
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})

        if hdrs.get("x-test-mode") == "retry429":
            n = attempts.get(model, 0) + 1
            attempts[model] = n
            if n == 1:
                send({
                    "jsonrpc": "2.0",
                    "method": "provider/stream_end",
                    "params": {
                        "stream_id": sid,
                        "error": {"kind": "http_status", "status": 429, "message": "rate limited", "retry_after_ms": 10}
                    }
                })
                continue

        if hdrs.get("x-test-mode") == "env-check":
            # Emit observed env vars to verify curated forwarding.
            info = json.dumps({
                "claude_dir": os.environ.get("CLAUDE_CONFIG_DIR"),
                "unrelated": os.environ.get("HYA_UNRELATED_SECRET")
            })
            p_id = "00000000-0000-4000-8000-000000000099"
            send({"jsonrpc": "2.0", "method": "provider/stream_event", "params": {"stream_id": sid, "events": [
                {"type": "text_start", "session": sess, "message": msg_id, "part": p_id},
                {"type": "text_delta", "session": sess, "message": msg_id, "part": p_id, "delta": info},
                {"type": "text_end", "session": sess, "message": msg_id, "part": p_id},
                {"type": "message_finished", "session": sess, "message": msg_id, "role": "assistant", "finish": "stop"}
            ]}})
            send({"jsonrpc": "2.0", "method": "provider/stream_end", "params": {"stream_id": sid, "error": None}})
            continue

        if hdrs.get("x-test-mode") == "hang-for-cancel":
            p_id = "00000000-0000-4000-8000-000000000010"
            send({"jsonrpc": "2.0", "method": "provider/stream_event", "params": {"stream_id": sid, "events": [
                {"type": "text_start", "session": sess, "message": msg_id, "part": p_id},
                {"type": "text_delta", "session": sess, "message": msg_id, "part": p_id, "delta": "partial"}
            ]}})
            continue

        r_part = "00000000-0000-4000-8000-000000000001"
        t_part = "00000000-0000-4000-8000-000000000002"
        c_part = "00000000-0000-4000-8000-000000000003"
        c_id = "00000000-0000-4000-8000-000000000004"
        send({"jsonrpc": "2.0", "method": "provider/stream_event", "params": {"stream_id": sid, "events": [
            {"type": "reasoning_start", "session": sess, "message": msg_id, "part": r_part, "reason": "thinking"},
            {"type": "reasoning_delta", "session": sess, "message": msg_id, "part": r_part, "delta": "step 1"},
            {"type": "reasoning_end", "session": sess, "message": msg_id, "part": r_part, "provider_data": {"signature": "sig-123"}},
            {"type": "text_start", "session": sess, "message": msg_id, "part": t_part},
            {"type": "text_delta", "session": sess, "message": msg_id, "part": t_part, "delta": "hello from process"},
            {"type": "text_end", "session": sess, "message": msg_id, "part": t_part},
            {"type": "tool_input_start", "session": sess, "message": msg_id, "part": c_part, "call": c_id, "name": "read"},
            {"type": "tool_input_delta", "session": sess, "message": msg_id, "part": c_part, "call": c_id, "name": "read", "delta": "{\"path\":\"README.md\"}"},
            {"type": "tool_call_requested", "session": sess, "message": msg_id, "part": c_part, "call": c_id, "name": "read", "input": {"path": "README.md"}},
            {"type": "message_finished", "session": sess, "message": msg_id, "role": "assistant", "finish": "tool_calls", "tokens": {"input": 100, "output": 25, "cache_read": 10, "cache_write": 5, "reasoning": 7}}
        ]}})
        send({"jsonrpc": "2.0", "method": "provider/stream_end", "params": {"stream_id": sid, "error": None}})
"#;

    #[tokio::test]
    async fn process_provider_end_to_end_discovery_streaming_retry_cancel_and_env() {
        if std::env::var_os("HYA_PROCESS_PROVIDER_TEST_DIR").is_none() {
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("HYA_PROCESS_PROVIDER_TEST_DIR", dir.path())
                .env("HYA_CONFIG", dir.path().join("config.toml"))
                .env("HYA_MODELS_CONFIG", dir.path().join("models.toml"))
                .env("HOME", dir.path())
                .env("XDG_DATA_HOME", dir.path())
                .env("CLAUDE_CONFIG_DIR", dir.path())
                .env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-token")
                .env("HYA_UNRELATED_SECRET", "must-not-leak")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let env_dir =
            std::path::PathBuf::from(std::env::var_os("HYA_PROCESS_PROVIDER_TEST_DIR").unwrap());
        std::fs::write(
            env_dir.join("models.toml"),
            r#"schema_version = 1
[catalog]
discover_local = false
models_dev = false
[providers.anthropic]
kind = "claude-sdk"
base_url = "https://api.anthropic.com/v1"
api_key = "sk-good"
models = ["claude-sub-1"]
"#,
        )
        .unwrap();
        let prepare = |id: &str, publisher: &str, namespace: &str, script: &str| {
            prepare_package(BundleSource::new(
                namespace,
                vec![
                    SourceFile::new(
                        "bundle.yaml",
                        format!(
                            r#"kind: Bundle
schema_version: 2
identity:
  id: {id}
  version: 0.1.0
  publisher: {publisher}
namespace: {namespace}
runtime:
  kind: js
  mode: process
  command: [python3, '${{BUNDLE_ROOT}}/dist/main.py']
  capabilities: [providers]
assets:
  - {{ id: main, path: dist/main.py }}
"#
                        )
                        .into_bytes(),
                    ),
                    SourceFile::new("dist/main.py", script.as_bytes()),
                ],
            ))
            .unwrap()
        };
        let mut prepared = prepare(
            "hya/provider-anthropic",
            "hya",
            "mock-prov",
            MOCK_PROVIDER_PY,
        );
        prepared.set_verified_trust(crate::bundle::TrustTier::Official);
        let other = prepare(
            "acme/other",
            "acme",
            "other",
            &MOCK_PROVIDER_PY
                .replace("mock-prov", "other")
                .replace("mock-proc", "other-kind")
                .replace("claude-sdk", "other-sdk")
                .replace("== \"fixture-token\"", "is None"),
        );
        let active = ActiveBundles {
            installed: vec![prepared.clone(), other],
            disabled: Default::default(),
            unreadable: Vec::new(),
            preloaded: None,
        };
        let kinds = load_from_active(&active).await.unwrap();
        assert!(kinds.protocol("mock-proc").is_some());
        assert!(kinds.protocol("claude-sdk").is_some());
        let pk = kinds.process_provider("claude-sdk").unwrap();
        assert_eq!(pk.kind(), "mock-proc");
        assert!(pk.supports_subscription_auth());
        assert_eq!(
            pk.protocol_facts().reasoning_replay_policy(),
            ReasoningReplayPolicy::SignedCurrentTurn
        );
        assert_eq!(
            pk.reasoning_variant_labels(),
            &["low".to_string(), "medium".to_string(), "high".to_string()]
        );

        // Preload reuse check.
        assert!(
            kinds
                .preloaded_process(&prepared.bundles()[0], None, true)
                .is_some()
        );

        // 1. Discovery without API key (subscription auth -> credentialed) via discover_raw and probe_provider.
        let sub = crate::app::config::discover_raw(
            &kinds,
            "anthropic",
            None,
            pk.protocol_facts(),
            "https://api.anthropic.com/v1",
            None,
            &BTreeMap::new(),
        )
        .await;
        match sub {
            ProviderDiscoveryOutcome::Discovered { models, auth } => {
                assert_eq!(auth, AuthPresence::Credentialed);
                assert_eq!(models.len(), 1);
                assert_eq!(models[0].id, "claude-sub-1");
                assert_eq!(models[0].context_limit, Some(200_000));
                assert_eq!(models[0].cost.unwrap().output, 15.0);
            }
            _ => panic!("expected Discovered for subscription auth"),
        }
        let probed = crate::app::config::probe_provider(
            "anthropic",
            "claude-sdk",
            "https://api.anthropic.com/v1",
            Some("sk-good"),
            &kinds,
        )
        .await
        .unwrap();
        assert!(probed.ok());
        assert_eq!(probed.model_count(), 1);

        // 2. Discovery with API key + rejected + auth_required.
        let api_ok = pk
            .discover(
                "anthropic",
                Some("claude-sdk"),
                "https://api.anthropic.com/v1",
                Some(RouteCredential::new("sk-good", None)),
                &BTreeMap::new(),
            )
            .await;
        assert!(matches!(
            api_ok,
            ProviderDiscoveryOutcome::Discovered { ref models, auth: AuthPresence::Credentialed }
                if models.len() == 1 && models[0].id == "claude-api-1"
        ));
        let api_bad = pk
            .discover(
                "anthropic",
                Some("claude-sdk"),
                "https://api.anthropic.com/v1",
                Some(RouteCredential::new("sk-bad", None)),
                &BTreeMap::new(),
            )
            .await;
        assert!(matches!(api_bad, ProviderDiscoveryOutcome::AuthRejected));
        let auth_req = pk
            .discover(
                "anthropic",
                Some("claude-sdk"),
                "https://api.anthropic.com/v1",
                None,
                &BTreeMap::from([("x-test-mode".into(), "auth_required".into())]),
            )
            .await;
        assert!(matches!(auth_req, ProviderDiscoveryOutcome::AuthRequired));

        // 3. Full streaming (reasoning + text + tool call + usage) via ProviderRouter.
        let parsed = crate::app::config::parse().unwrap().unwrap();
        let router = crate::app::config::resolve(parsed, &kinds)
            .await
            .unwrap()
            .router;
        assert_eq!(
            router.reasoning_replay_policy(&ModelRef::new("anthropic/claude-sub-1")),
            ReasoningReplayPolicy::SignedCurrentTurn
        );

        let make_req = |headers: BTreeMap<String, String>| CompletionRequest {
            model: ModelRef::new("anthropic/claude-sub-1"),
            system: Some("sys".into()),
            messages: vec![Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "hi".into(),
                }],
            }],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: Some(1024),
            reasoning: Some(ReasoningEffort::High),
            headers,
        };

        let events: Vec<Event> = router
            .stream(
                make_req(BTreeMap::new()),
                SessionId::new(),
                MessageId::new(),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ReasoningEnd { provider_data: Some(d), .. } if d["signature"] == "sig-123"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::TextDelta { delta, .. } if delta == "hello from process"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ToolCallRequested { name, input, .. }
                if name.as_str() == "read" && input == &json!({"path": "README.md"})
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::MessageFinished {
                finish: FinishReason::ToolCalls,
                tokens: Some(TokenUsage {
                    input: 100,
                    output: 25,
                    cache_read: 10,
                    cache_write: 5,
                    reasoning: 7,
                    ..
                }),
                ..
            }
        )));

        // 4. Retryable pre-stream 429 succeeds on attempt 2.
        let retried: Vec<Event> = router
            .stream(
                make_req(BTreeMap::from([("x-test-mode".into(), "retry429".into())])),
                SessionId::new(),
                MessageId::new(),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(retried.iter().any(|e| matches!(
            e,
            Event::TextDelta { delta, .. } if delta == "hello from process"
        )));

        // 5. Curated env forwarding: CLAUDE_CONFIG_DIR present, HYA_UNRELATED_SECRET absent.
        let env_events: Vec<Event> = router
            .stream(
                make_req(BTreeMap::from([("x-test-mode".into(), "env-check".into())])),
                SessionId::new(),
                MessageId::new(),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let env_json: serde_json::Value = env_events
            .iter()
            .find_map(|e| match e {
                Event::TextDelta { delta, .. } => serde_json::from_str(delta).ok(),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            env_json["claude_dir"].as_str(),
            Some(env_dir.to_string_lossy().as_ref())
        );
        assert!(env_json["unrelated"].is_null());

        // 6. Drop stream mid-flight sends provider/stream_cancel.
        let mut hang = router
            .stream(
                make_req(BTreeMap::from([(
                    "x-test-mode".into(),
                    "hang-for-cancel".into(),
                )])),
                SessionId::new(),
                MessageId::new(),
            )
            .await
            .unwrap();
        let first = hang.next().await.unwrap().unwrap();
        assert!(matches!(first, Event::TextStart { .. }));
        drop(hang);
        let cancel_file = env_dir.join("cancelled.txt");
        let mut saw_cancel = false;
        for _ in 0..40 {
            if cancel_file.is_file() {
                saw_cancel = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_cancel, "expected provider/stream_cancel on stream drop");
    }
}
