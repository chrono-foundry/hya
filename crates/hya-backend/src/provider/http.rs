//! `HttpProvider` — drives a `Protocol` over reqwest + SSE into the canonical
//! `Event` stream. One provider per upstream route, selected by the model id
//! it serves.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use hya_native_v3_wire::domain::{Message, MessageId, ModelRef, SessionId};
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};
use tokio::time::{sleep, timeout};

pub mod host_codec;
#[cfg(test)]
mod output_limit_tests;
#[cfg(test)]
mod shard_tests;
mod stream;
use host_codec::{Authority, EncodeInput, Encoded, HostEncoder, HostProtocol, Purpose};

use crate::provider::{
    Capabilities, CompactedWindow, CompletionRequest, EventStream, ModelCatalogSource,
    OpenAiChatDecoder, OpenAiChatProtocol, Protocol, Provider, ProviderError, ProviderModel,
    ReasoningEffort, RequestHeader, RequestPurpose, RouteCredential,
};

pub use crate::provider::router::BatchEventStream;
use crate::provider::router::CompletionRequestView;

const MAX_REQUEST_ATTEMPTS: usize = 3;
const BASE_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded request budget before successful response headers establish a stream.
/// Transport, HTTP 429/5xx and one forced auth refresh share this budget.
/// Established streams are never replayed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryConfig {
    /// Total request attempts per streamed completion, including the first.
    /// Clamped to at least 1.
    pub max_attempts: usize,
    /// Exponential backoff seed for the first retry (`2^attempt` growth).
    pub backoff_base: Duration,
    /// Ceiling for the exponential backoff and `Retry-After` waits.
    pub backoff_max: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: MAX_REQUEST_ATTEMPTS,
            backoff_base: BASE_RETRY_DELAY,
            backoff_max: MAX_RETRY_AFTER,
        }
    }
}

impl RetryConfig {
    /// Clamp caller-supplied values onto a usable budget.
    #[must_use]
    pub fn normalized(self) -> Self {
        Self {
            max_attempts: self.max_attempts.max(1),
            backoff_base: self.backoff_base,
            backoff_max: self.backoff_max.max(self.backoff_base),
        }
    }
}

/// HTTP transport, credentials and pre-stream request policy.
struct RouteCore {
    protocol: Arc<dyn Protocol>,
    credential: Option<RouteCredential>,
    session_headers: bool,
    bearer_resolver: Option<BearerResolver>,
    credential_resolver: Option<CredentialResolver>,
    auth_refresher: Option<AuthRefresher>,
    response_header_timeout: Duration,
    retry: RetryConfig,
    clients: [ClientShard; CLIENT_SHARDS],
    route_slots: Arc<Semaphore>,
    assign_shard: Mutex<()>,
}

const CLIENT_SHARDS: usize = 16;
const STREAMS_PER_SHARD: usize = 80;
const ROUTE_REQUESTS: usize = CLIENT_SHARDS * STREAMS_PER_SHARD;
static UPSTREAM_REQUESTS: Semaphore = Semaphore::const_new(2048);

struct ClientShard {
    client: OnceLock<Result<reqwest::Client, String>>,
    slots: Arc<Semaphore>,
}

impl ClientShard {
    fn builder() -> reqwest::ClientBuilder {
        // Reqwest keys connections by origin and applies the client's proxy
        // policy. Redirects could forward custom authentication headers.
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            // Until ALPN completes, the pool cannot tell that requests can
            // share a connection. Avoid racing a shard's cold TLS dials.
            .connector_layer(tower::limit::ConcurrencyLimitLayer::new(1))
            .pool_max_idle_per_host(1)
            .http2_adaptive_window(true)
    }
}

/// TLS configuration shared by every shard's client.
///
/// A client otherwise loads and parses the system root store itself, so each
/// shard put in use by concurrent streams would hold its own copy.
pub(crate) fn shared_tls() -> Result<&'static rustls::ClientConfig, String> {
    static TLS: OnceLock<Result<rustls::ClientConfig, String>> = OnceLock::new();
    TLS.get_or_init(|| {
        // Mirrors reqwest's own rustls setup for `rustls-tls-native-roots`.
        let native = rustls_native_certs::load_native_certs();
        let mut roots = rustls::RootCertStore::empty();
        let (valid, invalid) = roots.add_parsable_certificates(native.certs);
        if valid == 0 && invalid > 0 {
            return Err(format!(
                "zero valid certificates found in native root store: {:?}",
                native.errors
            ));
        }
        let provider = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(rustls::ALL_VERSIONS)
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(tls)
    })
    .as_ref()
    .map_err(Clone::clone)
}

impl Default for ClientShard {
    fn default() -> Self {
        Self {
            client: OnceLock::new(),
            slots: Arc::new(Semaphore::new(STREAMS_PER_SHARD)),
        }
    }
}

struct RequestSlot {
    // Release the shard before letting the next route waiter choose a shard.
    _shard: OwnedSemaphorePermit,
    _route: OwnedSemaphorePermit,
    _process: SemaphorePermit<'static>,
}

/// Bounded response-header wait for streaming completions and native compaction.
///
/// Reasoning endpoints behind large prompt contexts can legitimately take tens
/// of seconds to produce status line + headers, so 60s sits well above real
/// pre-header latency while keeping a hung route bounded and operator-visible.
/// A deadline miss becomes [`ProviderError::Transport`]. Configurable per route
/// via [`HttpProvider::with_response_header_timeout`].
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(60);

/// Bounded silence between SSE frames on an established stream.
///
/// The window opens as soon as headers arrive (covering the wait for the first
/// event) and resets on every delivered frame, so continuously streaming
/// responses have unlimited lifetime. Five minutes is deliberately generous:
/// live providers emit deltas, summaries, or keep-alive traffic far more often
/// even during long reasoning pauses, so normal think time cannot trip it,
/// while a wedged connection dies in bounded time. A miss is a post-stream
/// failure under the no-replay boundary: it surfaces exactly once and is never
/// retried or failed over. Configurable per route via
/// [`HttpProvider::with_idle_timeout`].
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Optional async live bearer source for re-resolving tokens on each stream.
///
/// Running asynchronously on the request's Tokio task makes OAuth token refresh
/// immediately abortable when the caller cancels or drops the stream future.
pub type BearerResolver = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<SecretString, ProviderError>> + Send>>
        + Send
        + Sync,
>;

/// Live credential and whether the request may use protocol-specific session headers.
pub type CredentialResolver = Arc<
    dyn Fn() -> Pin<
            Box<dyn Future<Output = Result<(Option<RouteCredential>, bool), ProviderError>> + Send>,
        > + Send
        + Sync,
>;

/// Optional async forced-refresh hook for the pre-stream auth-recovery level.
///
/// Invoked at most once per streamed request when a pre-stream HTTP 401/403
/// response suggests the resolved credential expired server-side even though
/// earlier resolutions succeeded. The hook receives the credential material
/// used by the failed request; on success [`HttpProvider`] re-resolves auth
/// headers exactly once and retries inside the existing
/// [`MAX_REQUEST_ATTEMPTS`] budget. If the hook fails with
/// [`ProviderError::AuthExpired`] (for example on an OAuth type mismatch
/// requiring route reload), that error surfaces directly; otherwise if the hook
/// is absent, fails, or leaves the credential unchanged, the original status
/// error surfaces unchanged.
pub type AuthRefresher = Arc<
    dyn Fn(SecretString) -> Pin<Box<dyn Future<Output = Result<(), ProviderError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Default)]
struct RouteModel {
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

/// Effective per-model pricing, capability, and request metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelMetadata {
    /// Published pricing.
    pub cost: Option<crate::provider::ModelCost>,
    /// Published input modalities.
    pub modalities_input: Option<Vec<String>>,
    /// Published output modalities.
    pub modalities_output: Option<Vec<String>>,
    /// Whether tools are supported.
    pub tools: Option<bool>,
    /// Whether the model supports prompt caching.
    pub prompt_cache: Option<bool>,
    /// Completion wire overrides.
    pub compat: crate::provider::ModelCompat,
}

/// One configured HTTP route: reqwest client + [`Protocol`] + SSE → [`EventStream`].
///
/// Owns SSE framing; the protocol decoder only sees data payloads. Redirects are
/// disabled so auth headers are never followed cross-origin.
pub struct HttpProvider {
    openai_chat: bool,
    host_codec: Option<Arc<dyn HostProtocol>>,
    identity: Arc<()>,
    /// Whether prompt-cache breakpoints are enabled on this route.
    prompt_caching: bool,
    id: String,
    protocol: Arc<dyn Protocol>,
    core: RouteCore,
    base_url: String,
    models: HashMap<String, RouteModel>,
    has_reasoning_variants: bool,
    caps: Capabilities,
    catalog_source: ModelCatalogSource,
    stream_idle_timeout: Duration,
}

/// Turn-local wire cache. Start a new revision whenever the logical request
/// changes. All opens for that revision can reuse the prepared body per route.
#[derive(Default)]
pub struct RequestBodyCache {
    prepared: Vec<PreparedBody>,
    chat: crate::provider::openai::ChatWireCache,
    tool_revision: Option<u64>,
    host_encoders: Vec<HostEncoderCache>,
}

impl RequestBodyCache {
    /// Discard cached encodings after the first changed rendered message.
    pub fn invalidate_from(&mut self, unchanged_messages: usize) {
        self.chat.invalidate_from(unchanged_messages);
        for entry in &mut self.host_encoders {
            entry.unchanged = entry.unchanged.min(unchanged_messages);
            entry.prepared = None;
        }
    }

    /// Start a request revision. Only the leading `unchanged_messages` from
    /// the previous revision and tools with the same revision may be reused.
    /// Use zero and `None` for history and tools replaced by a hook.
    pub fn begin_request(&mut self, unchanged_messages: usize, tool_revision: Option<u64>) {
        self.prepared.clear();
        self.invalidate_from(unchanged_messages);
        if tool_revision.is_none() || self.tool_revision != tool_revision {
            self.chat.invalidate_tools();
        }
        self.tool_revision = tool_revision;
    }
}

struct HostEncoderCache {
    route: Arc<()>,
    encoder: Box<dyn HostEncoder>,
    unchanged: usize,
    prepared: Option<HostPrepared>,
}

struct HostPrepared {
    model: ModelRef,
    reasoning: Option<ReasoningEffort>,
    has_bearer: bool,
    account_id: Option<String>,
    gateway_partition: bool,
    encoded: Arc<Encoded>,
}

#[derive(Clone)]
struct PreparedRequest {
    model: ModelRef,
    reasoning: Option<ReasoningEffort>,
    headers: BTreeMap<String, String>,
    body: Bytes,
}

#[derive(Clone, Copy)]
enum HttpBody<'a> {
    Bytes(&'a Bytes),
    Host {
        encoded: &'a Encoded,
        base_url: &'a str,
        initial_credential: Option<&'a RouteCredential>,
        authority: Authority<'a>,
    },
}

struct PreparedBody {
    route: Arc<()>,
    extra_headers: BTreeMap<String, String>,
    request: PreparedRequest,
}

/// Per-model token limits attached to an HTTP route.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelLimitOverride {
    /// Context window in tokens (`0` keeps the route default).
    pub context: u32,
    /// Max output tokens (`0` means unspecified). When set, it is the default
    /// and ceiling for the request's `max_output_tokens` on this model.
    pub output: u32,
}

impl HttpProvider {
    /// Open an SSE response and yield its decoded events in per-read batches.
    pub async fn stream_batches(
        &self,
        mut req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        if self.host_codec.is_some() {
            let model = req.model.clone();
            let reasoning = req.reasoning;
            return self
                .stream_view(
                    CompletionRequestView::new(&mut req, &model, reasoning),
                    session,
                    message,
                )
                .await;
        }
        let prepared = self.prepare_bytes(&mut req, None)?;
        self.open_encoded(prepared, session, message).await
    }

    /// Encode using the round's buffers, then open the stream with the encoded body.
    pub async fn stream_view(
        &self,
        view: CompletionRequestView<'_>,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        if let Some(codec) = &self.host_codec {
            let (request, model, reasoning, cache) = view.into_host_parts();
            return self
                .open_host_encoded(
                    codec.as_ref(),
                    request,
                    model,
                    reasoning,
                    cache,
                    session,
                    message,
                )
                .await;
        }
        let prepared = view.encode(|request, cache| self.prepare_bytes(request, cache))?;
        self.open_encoded(prepared, session, message).await
    }

    async fn open_encoded(
        &self,
        prepared: PreparedRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let PreparedRequest {
            model,
            reasoning,
            headers,
            body,
        } = prepared;
        let url = self.protocol.endpoint_url(&self.base_url, model.as_str());
        let (resp, slot) = self
            .core
            .send_request(
                &url,
                HttpBody::Bytes(&body),
                &headers,
                Some(model.as_str()),
                self.core.retry.max_attempts,
            )
            .await?;
        let decoder: Box<dyn crate::provider::wire::ChunkDecoder> = if self.openai_chat {
            Box::new(OpenAiChatDecoder::new(session, message))
        } else {
            Box::new(self.protocol.decoder(session, message, reasoning))
        };
        Ok(stream::start(resp, slot, decoder, self.stream_idle_timeout))
    }

    /// Mount an async host codec over the route metadata and HTTP transport.
    #[must_use]
    pub fn with_host_codec(mut self, codec: Arc<dyn HostProtocol>) -> Self {
        self.host_codec = Some(codec);
        self
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_host_encoded(
        &self,
        codec: &dyn HostProtocol,
        request: &CompletionRequest,
        model: &ModelRef,
        reasoning: Option<ReasoningEffort>,
        cache: Option<&mut RequestBodyCache>,
        session: SessionId,
        message: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let mut meta = CompletionRequest {
            model: model.clone(),
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: request.temperature,
            max_output_tokens: request.max_output_tokens,
            reasoning,
            headers: request.headers.clone(),
        };
        let (row, output_limit, images) = self.prepare_model(&mut meta);
        let mut compat = self
            .apply_compat_headers(&mut meta, row)
            .unwrap_or_default();
        compat.headers.clear();
        let (credential, session_headers) = self.core.active_credential().await?;
        let authority = Authority::new(Purpose::Completion, credential.as_ref(), session_headers);
        let (entry, tool_revision);
        let mut temporary;
        if let Some(cache) = cache {
            tool_revision = cache.tool_revision;
            let index = cache
                .host_encoders
                .iter()
                .position(|entry| Arc::ptr_eq(&entry.route, &self.identity));
            entry = match index {
                Some(index) => &mut cache.host_encoders[index],
                None => {
                    cache.host_encoders.push(HostEncoderCache {
                        route: self.identity.clone(),
                        encoder: codec.encoder(),
                        unchanged: 0,
                        prepared: None,
                    });
                    let index = cache.host_encoders.len() - 1;
                    &mut cache.host_encoders[index]
                }
            };
        } else {
            tool_revision = None;
            temporary = HostEncoderCache {
                route: self.identity.clone(),
                encoder: codec.encoder(),
                unchanged: 0,
                prepared: None,
            };
            entry = &mut temporary;
        }
        let encoded = if let Some(hit) = &entry.prepared
            && hit.model == meta.model
            && hit.reasoning == meta.reasoning
            && hit.has_bearer == authority.has_bearer
            && hit.account_id.as_deref() == authority.account_id
            && hit.gateway_partition == authority.gateway_partition
        {
            hit.encoded.clone()
        } else {
            let encoded = Arc::new(
                entry
                    .encoder
                    .encode(EncodeInput {
                        base_url: &self.base_url,
                        model: &meta.model,
                        session: Some(session),
                        authority,
                        messages: &request.messages,
                        system: request.system.as_deref(),
                        tools: &request.tools,
                        output_limit,
                        max_output_tokens: meta.max_output_tokens,
                        temperature: meta.temperature,
                        reasoning: meta.reasoning,
                        images,
                        prompt_cache: row
                            .and_then(|row| row.metadata.prompt_cache)
                            .unwrap_or(self.prompt_caching),
                        compat: &compat,
                        unchanged_messages: entry.unchanged,
                        tool_revision,
                    })
                    .await?,
            );
            entry.unchanged = request.messages.len();
            entry.prepared = Some(HostPrepared {
                model: meta.model.clone(),
                reasoning: meta.reasoning,
                has_bearer: authority.has_bearer,
                account_id: authority.account_id.map(str::to_owned),
                gateway_partition: authority.gateway_partition,
                encoded: encoded.clone(),
            });
            encoded
        };
        let (resp, slot) = self
            .core
            .send_request(
                &encoded.url,
                HttpBody::Host {
                    encoded: &encoded,
                    base_url: &self.base_url,
                    initial_credential: credential.as_ref(),
                    authority,
                },
                &meta.headers,
                Some(meta.model.as_str()),
                self.core.retry.max_attempts,
            )
            .await?;
        let decoder = codec.decoder(session, message, meta.reasoning).await?;
        Ok(stream::start_host(
            resp,
            slot,
            decoder,
            self.stream_idle_timeout,
        ))
    }

    /// Build a route using the built-in OpenAI Chat encoder and batched decoder.
    ///
    /// # Errors
    /// Returns the same configuration errors as [Self::new].
    pub fn new_openai_chat(
        id: impl Into<String>,
        base_url: &str,
        credential: Option<RouteCredential>,
        models: impl IntoIterator<Item = String>,
    ) -> Result<Self, ProviderError> {
        let mut route = Self::new(
            id,
            Arc::new(OpenAiChatProtocol),
            base_url,
            credential,
            models,
        )?;
        route.openai_chat = true;
        Ok(route)
    }

    /// Build a route speaking `protocol` at `base_url` with an optional Hya
    /// credential (an empty token counts as none) and the models claimed by
    /// this route.
    pub fn new(
        id: impl Into<String>,
        protocol: Arc<dyn Protocol>,
        base_url: &str,
        credential: Option<RouteCredential>,
        models: impl IntoIterator<Item = String>,
    ) -> Result<Self, ProviderError> {
        let base = base_url.trim_end_matches('/');
        let prompt_caching = protocol.supports_prompt_cache();
        Ok(Self {
            openai_chat: false,
            host_codec: None,
            identity: Arc::new(()),
            id: id.into(),
            protocol: Arc::clone(&protocol),
            core: RouteCore {
                protocol,
                credential: credential.filter(|credential| !credential.token().is_empty()),
                session_headers: true,
                bearer_resolver: None,
                credential_resolver: None,
                auth_refresher: None,
                response_header_timeout: RESPONSE_HEADER_TIMEOUT,
                retry: RetryConfig::default(),
                clients: std::array::from_fn(|_| ClientShard::default()),
                route_slots: Arc::new(Semaphore::new(ROUTE_REQUESTS)),
                assign_shard: Mutex::new(()),
            },
            base_url: base.to_owned(),
            models: models
                .into_iter()
                .map(|id| {
                    (
                        id,
                        RouteModel {
                            served: true,
                            ..RouteModel::default()
                        },
                    )
                })
                .collect(),
            catalog_source: ModelCatalogSource::Configured,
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
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
        })
    }

    /// Enable or disable prompt-cache breakpoints for this route (only
    /// effective when the protocol supports them).
    #[must_use]
    pub fn with_prompt_cache(mut self, enabled: bool) -> Self {
        self.prompt_caching = enabled && self.protocol.supports_prompt_cache();
        self.caps.prompt_caching = self.prompt_caching;
        self
    }

    /// Apply effective metadata to the models served by this route.
    #[must_use]
    pub fn with_model_metadata(
        mut self,
        entries: impl IntoIterator<Item = (String, ModelMetadata)>,
    ) -> Self {
        for (id, metadata) in entries {
            self.models.entry(id).or_default().metadata = metadata;
        }
        self
    }

    /// Control whether protocol-specific CLI/session headers are emitted on
    /// this route (`true` by default; `false` on foreign mixed-gateway model
    /// partitions).
    #[must_use]
    pub fn with_session_headers(mut self, enabled: bool) -> Self {
        self.core.session_headers = enabled;
        self
    }

    /// Re-resolve the bearer token on each stream (hot-reload for OAuth).
    #[must_use]
    pub fn with_bearer_resolver(mut self, resolver: BearerResolver) -> Self {
        self.core.bearer_resolver = Some(resolver);
        self
    }

    /// Resolve a complete credential and its session-header policy per attempt.
    #[must_use]
    pub fn with_credential_resolver(mut self, resolver: CredentialResolver) -> Self {
        self.core.credential_resolver = Some(resolver);
        self
    }

    /// Attach the single-shot forced-refresh hook (auth-recovery level).
    ///
    /// See [`AuthRefresher`] for the contract. Strictly pre-stream: once an
    /// event stream is established nothing is refreshed or replayed.
    #[must_use]
    pub fn with_auth_refresher(mut self, refresher: AuthRefresher) -> Self {
        self.core.auth_refresher = Some(refresher);
        self
    }

    /// Attach per-model reasoning variant lists (replaces kind defaults for those ids).
    #[must_use]
    pub fn with_model_reasoning_variants(
        mut self,
        variants: impl IntoIterator<Item = (String, Vec<String>)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.reasoning_variants = None;
        }
        self.has_reasoning_variants = false;
        for (id, value) in variants {
            self.has_reasoning_variants = true;
            self.models.entry(id).or_default().reasoning_variants = Some(value);
        }
        self
    }
    /// Attach configured per-model reasoning defaults.
    ///
    /// Keys are the bare upstream model ids used by this provider. A missing
    /// value means this route has no default metadata for that model; an
    /// explicit [`ReasoningEffort::Off`] is retained as a real `none` value.
    #[must_use]
    pub fn with_model_reasoning_defaults(
        mut self,
        defaults: impl IntoIterator<Item = (String, Option<ReasoningEffort>)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.reasoning_default = None;
        }
        for (id, value) in defaults
            .into_iter()
            .filter_map(|(id, value)| value.map(|value| (id, value)))
        {
            self.models.entry(id).or_default().reasoning_default = Some(value);
        }
        self
    }

    /// Attach per-model reasoning support declared by model metadata (remote
    /// model list or config `reasoning`). Models absent here publish
    /// [`ProviderModel::reasoning`] as unknown; this never changes which
    /// efforts a request may use.
    #[must_use]
    pub fn with_model_reasoning_declared(
        mut self,
        declared: impl IntoIterator<Item = (String, bool)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.reasoning_declared = None;
        }
        for (id, value) in declared {
            self.models.entry(id).or_default().reasoning_declared = Some(value);
        }
        self
    }

    /// Attach per-model context / max-output limits (configured `limit` blocks
    /// or the durable models cache). A non-zero `output` becomes the default
    /// and ceiling for that model's request `max_output_tokens`.
    #[must_use]
    pub fn with_model_limits(
        mut self,
        limits: impl IntoIterator<Item = (String, ModelLimitOverride)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.limit = None;
        }
        for (id, value) in limits {
            self.models.entry(id).or_default().limit = Some(value);
        }
        self
    }

    /// Attach per-model image-input support (config `modalities.input`
    /// contains `image`). Models without an entry report unknown.
    #[must_use]
    pub fn with_model_image_input(
        mut self,
        support: impl IntoIterator<Item = (String, bool)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.image_input = None;
        }
        for (id, value) in support {
            self.models.entry(id).or_default().image_input = Some(value);
        }
        self
    }

    /// Set the provenance emitted by this route's catalog rows.
    #[must_use]
    pub fn with_catalog_source(mut self, source: ModelCatalogSource) -> Self {
        self.catalog_source = source;
        self
    }

    /// Attach per-model display names (presentation only).
    #[must_use]
    pub fn with_model_display_names(
        mut self,
        names: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.display_name = None;
        }
        for (id, value) in names
            .into_iter()
            .filter(|(_, value)| !value.trim().is_empty())
        {
            self.models.entry(id).or_default().display_name = Some(value);
        }
        self
    }

    /// Attach per-model catalog provenance (`remote`, `config`, or
    /// `override`); models without an entry use the route-wide source from
    /// [`Self::with_catalog_source`].
    #[must_use]
    pub fn with_model_sources(
        mut self,
        sources: impl IntoIterator<Item = (String, ModelCatalogSource)>,
    ) -> Self {
        for row in self.models.values_mut() {
            row.source = None;
        }
        for (id, value) in sources {
            self.models.entry(id).or_default().source = Some(value);
        }
        self
    }

    /// Override the bounded response-header wait ([`RESPONSE_HEADER_TIMEOUT`])
    /// for this route — for gateways slower than the default anticipates, and
    /// for tests exercising the deadline.
    #[must_use]
    pub fn with_response_header_timeout(mut self, duration: Duration) -> Self {
        self.core.response_header_timeout = duration;
        self
    }

    /// Override the bounded SSE idle wait ([`STREAM_IDLE_TIMEOUT`]) for this
    /// route — for links with longer silences than the default assumes, and for
    /// tests exercising the deadline.
    #[must_use]
    pub fn with_idle_timeout(mut self, duration: Duration) -> Self {
        self.stream_idle_timeout = duration;
        self
    }

    /// Override the pre-stream attempt budget and backoff; see [`RetryConfig`].
    #[must_use]
    pub fn with_retry(mut self, retry: RetryConfig) -> Self {
        self.core.retry = retry.normalized();
        self
    }
}

impl RouteCore {
    async fn active_credential(&self) -> Result<(Option<RouteCredential>, bool), ProviderError> {
        if let Some(resolver) = &self.credential_resolver {
            return resolver().await;
        }
        let credential = if let Some(resolver) = &self.bearer_resolver {
            let token = resolver().await?;
            (!token.expose_secret().is_empty()).then(|| RouteCredential {
                token,
                account_id: self.credential.as_ref().and_then(|c| c.account_id.clone()),
            })
        } else {
            self.credential.clone()
        };
        Ok((credential, self.session_headers))
    }

    /// The protocol's auth headers for one request, and the token they used.
    async fn auth_headers(
        &self,
        model: Option<&str>,
    ) -> Result<(HeaderMap, Option<SecretString>), ProviderError> {
        let (credential, session_headers) = self.active_credential().await?;
        let protocol_headers = if session_headers {
            self.protocol
                .auth_headers(credential.as_ref(), RequestPurpose::Completion, model)
        } else {
            self.protocol.gateway_auth_headers(
                credential.as_ref(),
                RequestPurpose::Completion,
                model,
            )
        };
        let mut headers = HeaderMap::new();
        insert_headers(&mut headers, protocol_headers)?;
        Ok((headers, credential.map(|credential| credential.token)))
    }

    async fn request_headers(
        &self,
        extra: &BTreeMap<String, String>,
        model: Option<&str>,
    ) -> Result<(HeaderMap, Option<SecretString>), ProviderError> {
        let (mut headers, mut refresh_credential) = self.auth_headers(model).await?;
        for (name, value) in extra {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ProviderError::Http("invalid request header name".to_string()))?;
            if header_name == AUTHORIZATION {
                // A call-scoped Authorization override did not use the route's
                // bearer, so the route must not refresh its stored credential.
                refresh_credential = None;
            }
            headers.insert(
                header_name,
                header_value(value, true, "invalid request header value")?,
            );
        }
        Ok((headers, refresh_credential))
    }

    async fn request_slot(&self) -> Result<(&ClientShard, RequestSlot), ProviderError> {
        let (route, process) = timeout(self.response_header_timeout, async {
            let route = self
                .route_slots
                .clone()
                .acquire_owned()
                .await
                .unwrap_or_else(|_| unreachable!("route request budget is never closed"));
            let process = UPSTREAM_REQUESTS
                .acquire()
                .await
                .unwrap_or_else(|_| unreachable!("process request budget is never closed"));
            (route, process)
        })
        .await
        .map_err(|_| {
            ProviderError::Transport(format!(
                "upstream HTTP slot wait exceeded {:#?}",
                self.response_header_timeout
            ))
        })?;

        // Prefer the least busy shard so concurrent HTTP/1.1 requests can
        // dial in parallel. Ties favor the first shard for sequential reuse.
        let _assignment = self
            .assign_shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let shard = self
            .clients
            .iter()
            .rev()
            .max_by_key(|shard| shard.slots.available_permits())
            .unwrap_or_else(|| unreachable!("nonempty HTTP client pool"));
        let permit = shard
            .slots
            .clone()
            .try_acquire_owned()
            .unwrap_or_else(|_| unreachable!("route permit reserves a shard slot"));
        Ok((
            shard,
            RequestSlot {
                _shard: permit,
                _route: route,
                _process: process,
            },
        ))
    }

    /// Send a JSON POST with a bounded response-header wait on each attempt.
    /// `max_attempts` includes the initial request and any retries.
    async fn send_request(
        &self,
        url: &str,
        body: HttpBody<'_>,
        extra_headers: &BTreeMap<String, String>,
        model: Option<&str>,
        max_attempts: usize,
    ) -> Result<(reqwest::Response, RequestSlot), ProviderError> {
        let (shard, slot) = self.request_slot().await?;
        let client = shard
            .client
            .get_or_init(|| {
                let tls = shared_tls()?.clone();
                ClientShard::builder()
                    .use_preconfigured_tls(tls)
                    .build()
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| ProviderError::Http(error.clone()))?;
        let max_attempts = max_attempts.max(1);
        let started = Instant::now();
        // Auth-recovery level: the forced-refresh retry fires at most once per
        // request and always occupies one of the attempt slots below — it never
        // extends the budget, so broken credentials cannot degrade into a
        // refresh/retry loop. Once a response succeeds, no refresh or retry
        // exists anymore (no-replay boundary above us).
        let mut auth_recovered = false;
        for attempt in 0..max_attempts {
            // Resolve auth exactly once per attempt. The captured value is the
            // credential this request sent, even if another concurrent request
            // rotates storage before this response is handled.
            let (mut headers, attempted_credential) = match body {
                HttpBody::Bytes(_) => self.request_headers(extra_headers, model).await?,
                HttpBody::Host {
                    encoded,
                    base_url,
                    initial_credential,
                    authority,
                } => {
                    let refreshed;
                    let credential = if attempt == 0 {
                        initial_credential
                    } else {
                        let (credential, session_headers) = self.active_credential().await?;
                        if Authority::new(authority.purpose, credential.as_ref(), session_headers)
                            != authority
                        {
                            return Err(ProviderError::Http(
                                "route credential scope changed during retry".into(),
                            ));
                        }
                        refreshed = credential;
                        refreshed.as_ref()
                    };
                    let headers = encoded.header_map(
                        base_url,
                        credential,
                        !authority.gateway_partition,
                        extra_headers,
                    )?;
                    let attempted = (!encoded.bindings.is_empty()
                        && !extra_headers
                            .keys()
                            .any(|name| name.eq_ignore_ascii_case("authorization")))
                    .then(|| credential.map(|credential| credential.token.clone()))
                    .flatten();
                    (headers, attempted)
                }
            };
            let body = match body {
                HttpBody::Bytes(bytes) => reqwest::Body::from(bytes.clone()),
                HttpBody::Host { encoded, .. } => {
                    headers.insert(
                        reqwest::header::CONTENT_LENGTH,
                        HeaderValue::from(encoded.content_length()),
                    );
                    encoded.body()
                }
            };
            let result = timeout(
                self.response_header_timeout,
                client
                    .post(url)
                    .header(CONTENT_TYPE, "application/json")
                    .headers(headers)
                    .body(body)
                    .send(),
            )
            .await;
            let error = match result {
                Ok(Ok(response)) if response.status().is_success() => {
                    return Ok((response, slot));
                }
                Ok(Ok(response)) => {
                    let status = response.status().as_u16();
                    let try_refresh = !auth_recovered
                        && self.auth_refresher.is_some()
                        && (status == 401 || status == 403)
                        // Budget integrity: only fire while the retried
                        // request still fits inside the attempt cap.
                        && attempt + 1 < max_attempts;
                    if try_refresh && let Some(refresher) = &self.auth_refresher {
                        let original = response_error(response).await;
                        if let Some(stale) = attempted_credential {
                            match refresher(stale.clone()).await {
                                Ok(()) => {
                                    let rotated =
                                        self.active_credential().await.is_ok_and(|(current, _)| {
                                            current.as_ref().map(RouteCredential::token)
                                                != Some(stale.expose_secret().as_str())
                                        });
                                    if rotated {
                                        auth_recovered = true;
                                        continue;
                                    }
                                }
                                Err(auth_err @ ProviderError::AuthExpired { .. }) => {
                                    // Surface credential-type mismatch / re-login errors directly
                                    // instead of masking them behind the stale 401/403.
                                    return Err(auth_err);
                                }
                                Err(_) => {}
                            }
                        }
                        // Hook absent, failing, or yielding the same
                        // credential: surface the original status unchanged.
                        return Err(original);
                    }
                    response_error(response).await
                }
                Ok(Err(error)) => ProviderError::Transport(error.to_string()),
                // Headers never arrived within the deadline: classify exactly
                // like other pre-stream transport failures so the remaining
                // attempts still run.
                Err(_elapsed) => ProviderError::Transport(format!(
                    "no response headers within {:#?}",
                    self.response_header_timeout
                )),
            };
            if attempt + 1 == max_attempts || !error.is_retryable_before_stream() {
                let attempts = attempt + 1;
                if attempts > 1 && error.is_retryable_before_stream() {
                    let detail = format!(
                        "after {attempts} attempts over {:.1}s",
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
                        ProviderError::Transport(message) => {
                            ProviderError::Transport(format!("{detail}: {message}"))
                        }
                        other => other,
                    });
                }
                return Err(error);
            }
            sleep(retry_delay(&error, attempt, &self.retry)).await;
        }
        Err(ProviderError::Transport(
            "provider request exhausted without a response".to_string(),
        ))
    }
}

impl HttpProvider {
    /// Config `kind` label of the protocol this route speaks.
    ///
    /// A provider whose model entries override `kind` is partitioned into one
    /// route per effective protocol, all sharing the provider id; this getter
    /// tells the protocols apart for diagnostics and tests.
    #[must_use]
    pub fn kind(&self) -> &str {
        self.protocol.kind()
    }

    /// Merge route defaults with any per-model limit overrides.
    fn caps_for_model(&self, row: Option<&RouteModel>) -> Capabilities {
        let mut caps = self.caps.clone();
        if let Some(limit) = row.and_then(|row| row.limit.as_ref()) {
            if limit.context > 0 {
                caps.max_context = limit.context;
            }
            caps.max_output = limit.output;
        }
        if let Some(row) = row {
            caps.cost = row.metadata.cost;
            caps.modalities_input
                .clone_from(&row.metadata.modalities_input);
            caps.modalities_output
                .clone_from(&row.metadata.modalities_output);
            if let Some(tools) = row.metadata.tools {
                caps.streaming_tool_calls = tools;
            }
            if let Some(prompt_cache) = row.metadata.prompt_cache {
                caps.prompt_caching = prompt_cache;
            }
        }
        if let Some(image_input) = row.and_then(|row| row.image_input) {
            caps.image_input = Some(image_input);
        }
        if self.has_reasoning_variants || row.is_some_and(|row| row.reasoning_default.is_some()) {
            caps.reasoning_request = true;
        }
        caps
    }

    /// Capabilities published on a catalog row: [`Self::caps_for_model`],
    /// except that the context window is the model's known limit or 0 when
    /// unknown (the route-wide default is a runtime fallback, not metadata).
    fn catalog_caps_for_model(&self, row: &RouteModel) -> Capabilities {
        let mut caps = self.caps_for_model(Some(row));
        caps.max_context = row.limit.as_ref().map_or(0, |limit| limit.context);
        caps
    }

    /// Prepare a candidate's wire body without opening a connection.
    pub fn encoded_body_bytes(
        &self,
        view: CompletionRequestView<'_>,
    ) -> Result<Bytes, ProviderError> {
        view.encode(|request, cache| self.prepare_bytes(request, cache))
            .map(|prepared| prepared.body)
    }

    /// The JSON body this route sends for `req`.
    ///
    /// # Errors
    /// Same as a completion request: unknown model or encoding failure.
    pub fn encoded_body(&self, mut req: CompletionRequest) -> Result<Value, ProviderError> {
        let (row, output_limit, images) = self.prepare_model(&mut req);
        let compat = self.apply_compat_headers(&mut req, row);
        self.encode_value(&mut req, row, output_limit, images, compat.as_ref())
    }

    fn prepare_bytes(
        &self,
        req: &mut CompletionRequest,
        mut cache: Option<&mut RequestBodyCache>,
    ) -> Result<PreparedRequest, ProviderError> {
        let (row, output_limit, images) = self.prepare_model(req);
        if let Some(hit) = cache.as_ref().and_then(|cache| {
            cache.prepared.iter().find(|entry| {
                Arc::ptr_eq(&entry.route, &self.identity)
                    && entry.request.model == req.model
                    && entry.request.reasoning == req.reasoning
                    && entry.extra_headers == req.headers
            })
        }) {
            return Ok(hit.request.clone());
        }

        let extra_headers = cache.as_ref().map(|_| req.headers.clone());
        let compat = self.apply_compat_headers(req, row);
        // The built-in Chat protocol has no post-encode hook. The ABI
        // protocol path still gives hooks the mutable JSON value and headers.
        let body = if self.openai_chat {
            let compat =
                compat.unwrap_or_else(|| crate::provider::openai::model_compat(req).clone());
            let mut uncached = crate::provider::openai::ChatWireCache::default();
            let chat = cache
                .as_mut()
                .map_or(&mut uncached, |cache| &mut cache.chat);
            chat.encode(req, images, &compat)?
        } else {
            let value = self.encode_value(req, row, output_limit, images, compat.as_ref())?;
            Bytes::from(serde_json::to_vec(&value).map_err(json_error)?)
        };
        let prepared = PreparedRequest {
            model: req.model.clone(),
            reasoning: req.reasoning,
            headers: std::mem::take(&mut req.headers),
            body,
        };
        if let (Some(cache), Some(extra_headers)) = (cache, extra_headers) {
            cache.prepared.push(PreparedBody {
                route: Arc::clone(&self.identity),
                extra_headers,
                request: prepared.clone(),
            });
        }
        Ok(prepared)
    }

    /// Apply the upstream model id and its default and maximum output budget.
    fn prepare_model(
        &self,
        req: &mut CompletionRequest,
    ) -> (Option<&RouteModel>, Option<u32>, bool) {
        let row = self
            .served_model_name(&req.model)
            .and_then(|id| self.models.get(id));
        let caps = row.map(|row| self.caps_for_model(Some(row)));
        let output_limit = caps
            .as_ref()
            .map(|caps| caps.max_output)
            .filter(|limit| *limit > 0);
        let images = caps.is_some_and(|caps| self.sends_tool_images(&caps));
        if let Some(model_id) = self.served_model_id(&req.model) {
            req.model = ModelRef::new(model_id);
        }
        if let Some(limit) = output_limit {
            req.max_output_tokens = Some(req.max_output_tokens.map_or(limit, |max| max.min(limit)));
        }
        (row, output_limit, images)
    }

    fn apply_compat_headers(
        &self,
        req: &mut CompletionRequest,
        row: Option<&RouteModel>,
    ) -> Option<crate::provider::ModelCompat> {
        let row = row?;
        let registry = crate::provider::registry::embedded_registry();
        let mut compat = registry
            .get(self.protocol.kind(), req.model.as_str())
            .or_else(|| registry.get("deepseek", req.model.as_str()))
            .map_or_else(crate::provider::ModelCompat::default, |model| {
                model.compat.clone()
            });
        compat.overlay(&row.metadata.compat);
        let headers = std::mem::take(&mut req.headers);
        req.headers = compat.headers.clone();
        req.headers.extend(headers);
        Some(compat)
    }

    fn encode_value(
        &self,
        req: &mut CompletionRequest,
        row: Option<&RouteModel>,
        output_limit: Option<u32>,
        images: bool,
        compat: Option<&crate::provider::ModelCompat>,
    ) -> Result<Value, ProviderError> {
        let mut body = if let Some(compat) = compat {
            self.protocol
                .encode_with_compat(req, output_limit, images, compat)?
        } else {
            self.protocol.encode_for_model(req, output_limit, images)?
        };
        self.protocol.post_encode(
            &mut body,
            &mut req.headers,
            row.and_then(|row| row.metadata.prompt_cache)
                .unwrap_or(self.prompt_caching),
        );
        Ok(body)
    }

    /// Return the claimed bare model id without allocating.
    fn served_model_name<'a>(&'a self, model: &'a ModelRef) -> Option<&'a str> {
        let base = match model.as_str().rsplit_once('#') {
            Some((head, variant)) if !variant.is_empty() => head,
            _ => model.as_str(),
        };
        if self.models.get(base).is_some_and(|row| row.served) {
            return Some(base);
        }
        if let Some((provider_id, model_id)) = base.split_once('/')
            && provider_id == self.id
            && self.models.get(model_id).is_some_and(|row| row.served)
        {
            return Some(model_id);
        }
        None
    }

    /// Resolve a claimed model to the bare upstream id for request encoding.
    fn served_model_id(&self, model: &ModelRef) -> Option<String> {
        self.served_model_name(model).map(str::to_owned)
    }
}

pub(crate) fn json_error(error: serde_json::Error) -> ProviderError {
    ProviderError::Http(error.to_string())
}

/// Insert protocol-built headers into `headers`.
pub(crate) fn insert_headers(
    headers: &mut HeaderMap,
    extra: Vec<RequestHeader>,
) -> Result<(), ProviderError> {
    for header in extra {
        let name = HeaderName::from_bytes(header.name.as_bytes())
            .map_err(|_| ProviderError::Http("invalid auth header name".to_string()))?;
        headers.insert(
            name,
            header_value(&header.value, header.sensitive, "invalid auth header value")?,
        );
    }
    Ok(())
}

fn header_value(value: &str, sensitive: bool, error: &str) -> Result<HeaderValue, ProviderError> {
    let mut header =
        HeaderValue::from_str(value).map_err(|_| ProviderError::Http(error.to_owned()))?;
    header.set_sensitive(sensitive);
    Ok(header)
}

async fn response_error(response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_retry_after);
    let text = timeout(ERROR_BODY_TIMEOUT, response.text())
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let message = text.chars().take(500).collect();
    ProviderError::HttpStatus {
        status,
        message,
        retry_after,
    }
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    Some(
        retry_at
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(MAX_RETRY_AFTER),
    )
}

fn retry_delay(error: &ProviderError, attempt: usize, retry: &RetryConfig) -> Duration {
    if let Some(delay) = error.retry_after() {
        return delay.min(MAX_RETRY_AFTER).min(retry.backoff_max);
    }
    let exponent = u32::try_from(attempt).unwrap_or(u32::MAX).min(8);
    let base = retry
        .backoff_base
        .saturating_mul(2_u32.saturating_pow(exponent))
        .min(retry.backoff_max);
    let jitter_percent = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(100, |elapsed| 75 + elapsed.subsec_nanos() % 51);
    base.saturating_mul(jitter_percent) / 100
}

#[async_trait]
impl Provider for HttpProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        let served = self.served_model_name(model)?;
        Some(self.caps_for_model(self.models.get(served)))
    }

    fn sends_tool_images(&self, caps: &Capabilities) -> bool {
        self.protocol.supports_tool_images() && caps.image_input == Some(true)
    }

    fn reasoning_replay_policy(&self) -> crate::provider::ReasoningReplayPolicy {
        self.protocol.reasoning_replay_policy()
    }

    fn reasoning_default(&self, model: &ModelRef) -> Option<ReasoningEffort> {
        let served_model = self.served_model_name(model)?;
        self.models
            .get(served_model)
            .and_then(|row| row.reasoning_default.as_ref())
            .copied()
    }

    fn supports_reasoning_effort(&self, model: &ModelRef, effort: ReasoningEffort) -> Option<bool> {
        let served_model = self.served_model_name(model)?;
        if effort == ReasoningEffort::Off {
            return Some(true);
        }
        if !self.caps.reasoning_request {
            return Some(false);
        }
        if let Some(variants) = self
            .models
            .get(served_model)
            .and_then(|row| row.reasoning_variants.as_ref())
        {
            return Some(
                variants
                    .iter()
                    .any(|variant| ReasoningEffort::parse(variant) == Some(effort)),
            );
        }
        Some(
            self.protocol
                .reasoning_variant_labels()
                .iter()
                .any(|variant| ReasoningEffort::parse(variant) == Some(effort)),
        )
    }

    fn catalog(&self) -> Vec<ProviderModel> {
        let variants = if self.caps.reasoning_request {
            self.protocol
                .reasoning_variant_labels()
                .iter()
                .map(|label| (*label).to_string())
                .collect()
        } else {
            Vec::new()
        };
        let mut models: Vec<_> = self.models.iter().filter(|(_, row)| row.served).collect();
        models.sort_unstable_by_key(|(id, _)| *id);
        models
            .into_iter()
            .map(|(model, row)| ProviderModel {
                provider_id: self.id.clone(),
                model_id: model.clone(),
                capabilities: self.catalog_caps_for_model(row),
                reasoning_variants: row
                    .reasoning_variants
                    .clone()
                    .unwrap_or_else(|| variants.clone()),
                reasoning_default: row.reasoning_default,
                reasoning: row.reasoning_declared,
                display_name: row.display_name.clone(),
                source: row.source.unwrap_or(self.catalog_source),
            })
            .collect()
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.stream_batches(req, session, message)
            .await
            .map(crate::provider::router::flatten_batches)
    }

    async fn compact_responses(
        &self,
        model: &ModelRef,
        messages: &[Message],
        system: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        if let Some(codec) = &self.host_codec {
            let model = ModelRef::new(self.served_model_name(model).unwrap_or(model.as_str()));
            let (credential, session_headers) = self.core.active_credential().await?;
            let authority =
                Authority::new(Purpose::Compaction, credential.as_ref(), session_headers);
            let Some(encoded) = codec
                .compact_request(EncodeInput {
                    base_url: &self.base_url,
                    model: &model,
                    session: None,
                    authority,
                    system,
                    messages,
                    tools: &[],
                    output_limit: None,
                    max_output_tokens: None,
                    reasoning: None,
                    temperature: None,
                    images: self
                        .capabilities(&model)
                        .is_some_and(|caps| self.sends_tool_images(&caps)),
                    prompt_cache: false,
                    compat: &crate::provider::ModelCompat::default(),
                    unchanged_messages: 0,
                    tool_revision: None,
                })
                .await?
            else {
                return Ok(None);
            };
            let (response, slot) = self
                .core
                .send_request(
                    &encoded.url,
                    HttpBody::Host {
                        encoded: &encoded,
                        base_url: &self.base_url,
                        initial_credential: credential.as_ref(),
                        authority,
                    },
                    &BTreeMap::new(),
                    Some(model.as_str()),
                    1,
                )
                .await?;
            let payload = response
                .bytes()
                .await
                .map_err(|error| ProviderError::Http(error.to_string()))?;
            drop(slot);
            return Ok(Some(CompactedWindow {
                items: codec.compact_reply(payload.to_vec()).await?,
            }));
        }
        let Some(wire) = self.protocol.compaction() else {
            return Ok(None);
        };
        let model_id = self
            .served_model_id(model)
            .unwrap_or_else(|| model.as_str().to_string());
        let images = self
            .capabilities(model)
            .is_some_and(|caps| self.sends_tool_images(&caps));
        let body = wire.encode(messages, system, &model_id, images)?;
        let body = Bytes::from(serde_json::to_vec(&body).map_err(json_error)?);
        let (resp, slot) = self
            .core
            .send_request(
                &wire.endpoint(&self.base_url),
                HttpBody::Bytes(&body),
                &BTreeMap::new(),
                Some(&model_id),
                1,
            )
            .await?;
        let payload: Value = resp
            .json()
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        drop(slot);
        Ok(Some(CompactedWindow {
            items: wire.parse(&payload)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::provider::{Decoder, OpenAiChatProtocol};
    use hya_native_v3_wire::domain::{MessageId, SessionId};

    fn credential(token: &str, account_id: Option<&str>) -> Option<RouteCredential> {
        Some(RouteCredential::new(token, account_id.map(str::to_string)))
    }

    #[tokio::test]
    async fn credentialless_openai_route_omits_authorization() {
        let provider = HttpProvider::new(
            "openai",
            Arc::new(OpenAiChatProtocol),
            "https://example/v1",
            None,
            ["gpt-5".to_string()],
        )
        .unwrap();
        let (headers, _) = provider
            .core
            .request_headers(&BTreeMap::new(), None)
            .await
            .unwrap();
        assert!(!headers.contains_key(AUTHORIZATION));
    }

    #[tokio::test]
    async fn credentialless_protocols_never_emit_empty_secret_headers() {
        let protocols: [Arc<dyn Protocol>; 2] =
            [Arc::new(OpenAiChatProtocol), Arc::new(HeaderProtocol)];
        for protocol in protocols {
            let label = protocol.kind().to_string();
            let provider = HttpProvider::new(
                "provider",
                protocol,
                "https://example/v1",
                credential("", Some("account")),
                ["model".to_string()],
            )
            .unwrap();
            let (headers, refresh) = provider
                .core
                .request_headers(&BTreeMap::new(), Some("model"))
                .await
                .unwrap();
            assert!(refresh.is_none(), "{label}");
            for name in ["authorization", "x-token", "x-account"] {
                assert!(!headers.contains_key(name), "{label} sent {name}");
            }
        }
    }

    /// A protocol with its own headers, to pin what the transport does with them.
    struct HeaderProtocol;

    impl Protocol for HeaderProtocol {
        fn kind(&self) -> &str {
            "test-headers"
        }
        fn description(&self) -> &str {
            "test protocol"
        }
        fn auth_headers(
            &self,
            credential: Option<&RouteCredential>,
            purpose: RequestPurpose,
            model: Option<&str>,
        ) -> Vec<RequestHeader> {
            let mut headers = vec![RequestHeader::new(
                "x-purpose",
                format!("{purpose:?}"),
                false,
            )];
            if let Some(credential) = credential {
                headers.push(RequestHeader::new("x-token", credential.token(), true));
                if let Some(account) = &credential.account_id {
                    headers.push(RequestHeader::new("x-account", account, false));
                }
            }
            if let Some(model) = model {
                headers.push(RequestHeader::new("x-model", model, false));
            }
            headers
        }
        fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
            OpenAiChatProtocol.encode(req)
        }
        fn decoder(
            &self,
            session: SessionId,
            message: MessageId,
            reasoning: Option<ReasoningEffort>,
        ) -> Box<dyn Decoder> {
            OpenAiChatProtocol.decoder(session, message, reasoning)
        }
    }

    #[tokio::test]
    async fn http_provider_applies_protocol_auth_headers_with_sensitivity_and_model() {
        let provider = HttpProvider::new(
            "route",
            Arc::new(HeaderProtocol),
            "https://example/v1",
            credential("static", Some("acct")),
            ["model".to_string()],
        )
        .unwrap();
        let (headers, refresh) = provider
            .core
            .request_headers(&BTreeMap::new(), Some("served-model"))
            .await
            .unwrap();
        assert_eq!(
            refresh.as_ref().map(|s| s.expose_secret().as_str()),
            Some("static")
        );
        assert_eq!(headers["x-purpose"], "Completion");
        assert_eq!(headers["x-token"], "static");
        assert!(headers["x-token"].is_sensitive());
        assert!(!headers["x-account"].is_sensitive());
        assert_eq!(headers["x-model"], "served-model");

        // A live resolver replaces the token; the account id stays with the route.
        let resolved = provider.with_bearer_resolver(Arc::new(|| {
            Box::pin(async { Ok(SecretString::new("fresh".to_string())) })
        }));
        let (headers, refresh) = resolved
            .core
            .request_headers(&BTreeMap::new(), None)
            .await
            .unwrap();
        assert_eq!(
            refresh.as_ref().map(|s| s.expose_secret().as_str()),
            Some("fresh")
        );
        assert_eq!(headers["x-token"], "fresh");
        assert_eq!(headers["x-account"], "acct");
        assert!(!headers.contains_key("x-model"));
    }

    use crate::provider::{DevProvider, ProviderRouter};

    #[test]
    fn retry_after_seconds_are_parsed_and_bounded() {
        assert_eq!(parse_retry_after("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_retry_after("600"), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after("not-a-delay"), None);
    }

    fn provider() -> Result<HttpProvider, ProviderError> {
        HttpProvider::new(
            "12th",
            Arc::new(OpenAiChatProtocol),
            "https://example/v1",
            credential("key", None),
            ["claude-opus-4-8".to_string(), "gpt-5.5".to_string()],
        )
    }

    #[test]
    fn catalog_rows_carry_per_model_display_names_and_sources() -> Result<(), ProviderError> {
        let provider = provider()?
            .with_catalog_source(ModelCatalogSource::Discovered)
            .with_model_display_names([("gpt-5.5".to_string(), "GPT 5.5".to_string())])
            .with_model_sources([(
                "claude-opus-4-8".to_string(),
                ModelCatalogSource::Overridden,
            )]);
        let rows = Provider::catalog(&provider);
        let gpt = rows.iter().find(|row| row.model_id == "gpt-5.5").unwrap();
        assert_eq!(gpt.display_name.as_deref(), Some("GPT 5.5"));
        assert_eq!(gpt.source, ModelCatalogSource::Discovered);
        let claude = rows
            .iter()
            .find(|row| row.model_id == "claude-opus-4-8")
            .unwrap();
        assert_eq!(claude.display_name, None);
        assert_eq!(claude.source, ModelCatalogSource::Overridden);
        Ok(())
    }

    #[test]
    fn metadata_builders_filter_empty_values_without_registering_models()
    -> Result<(), ProviderError> {
        let provider = provider()?
            .with_model_display_names([
                ("gpt-5.5".to_string(), "GPT".to_string()),
                ("gpt-5.5".to_string(), " ".to_string()),
                ("unserved".to_string(), "Other".to_string()),
            ])
            .with_model_reasoning_defaults([
                ("gpt-5.5".to_string(), Some(ReasoningEffort::High)),
                ("gpt-5.5".to_string(), None),
            ]);
        let rows = provider.catalog();
        let row = rows.iter().find(|row| row.model_id == "gpt-5.5").unwrap();
        assert_eq!(row.display_name.as_deref(), Some("GPT"));
        assert_eq!(row.reasoning_default, Some(ReasoningEffort::High));
        assert!(provider.capabilities(&ModelRef::new("unserved")).is_none());
        assert!(!rows.iter().any(|row| row.model_id == "unserved"));
        Ok(())
    }

    #[test]
    fn resolves_bare_prefixed_and_variant_model_refs() -> Result<(), ProviderError> {
        let p = provider()?;
        assert_eq!(
            p.served_model_id(&ModelRef::new("claude-opus-4-8"))
                .as_deref(),
            Some("claude-opus-4-8"),
        );
        assert_eq!(
            p.served_model_id(&ModelRef::new("12th/claude-opus-4-8"))
                .as_deref(),
            Some("claude-opus-4-8"),
        );
        assert_eq!(
            p.served_model_id(&ModelRef::new("12th/claude-opus-4-8#high"))
                .as_deref(),
            Some("claude-opus-4-8"),
        );
        assert!(p.capabilities(&ModelRef::new("12th/gpt-5.5")).is_some());
        Ok(())
    }

    #[test]
    fn rejects_unknown_and_foreign_provider_refs() -> Result<(), ProviderError> {
        let p = provider()?;
        assert!(
            p.served_model_id(&ModelRef::new("other/claude-opus-4-8"))
                .is_none()
        );
        assert!(
            p.served_model_id(&ModelRef::new("claude-sonnet-4-6"))
                .is_none()
        );
        assert!(
            p.capabilities(&ModelRef::new("12th/unknown-model"))
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn chat_reasoning_variants_follow_the_openai_vocabulary() {
        assert_eq!(
            OpenAiChatProtocol.reasoning_variant_labels(),
            ["minimal", "low", "medium", "high", "xhigh"]
        );
    }

    #[test]
    fn per_model_reasoning_defaults_resolve_bare_and_prefixed_refs() -> Result<(), ProviderError> {
        let provider = provider()?.with_model_reasoning_defaults([
            ("claude-opus-4-8".to_string(), Some(ReasoningEffort::High)),
            ("gpt-5.5".to_string(), Some(ReasoningEffort::Off)),
        ]);
        assert_eq!(
            provider.reasoning_default(&ModelRef::new("claude-opus-4-8")),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            provider.reasoning_default(&ModelRef::new("12th/claude-opus-4-8#high")),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            provider.reasoning_default(&ModelRef::new("12th/gpt-5.5")),
            Some(ReasoningEffort::Off)
        );
        assert_eq!(
            provider.reasoning_default(&ModelRef::new("12th/missing")),
            None
        );
        Ok(())
    }

    #[test]
    fn router_default_uses_first_claiming_provider() -> Result<(), ProviderError> {
        let first = provider()?;
        let second = provider()?.with_model_reasoning_defaults([(
            "claude-opus-4-8".to_string(),
            Some(ReasoningEffort::High),
        )]);
        let router = ProviderRouter::new()
            .with(Arc::new(first))
            .with(Arc::new(second));
        assert_eq!(
            router.reasoning_default(&ModelRef::new("12th/claude-opus-4-8")),
            None,
            "a later provider must not override the first claiming route"
        );
        assert_eq!(
            router.reasoning_default(&ModelRef::new("12th/unknown")),
            None
        );
        Ok(())
    }
    #[test]
    fn provider_effort_capability_is_route_specific_and_allocation_free()
    -> Result<(), ProviderError> {
        let provider = provider()?
            .with_model_reasoning_variants([("gpt-5.5".to_string(), vec!["low".to_string()])]);
        assert_eq!(
            provider
                .supports_reasoning_effort(&ModelRef::new("12th/gpt-5.5"), ReasoningEffort::Low,),
            Some(true)
        );
        assert_eq!(
            provider
                .supports_reasoning_effort(&ModelRef::new("12th/gpt-5.5"), ReasoningEffort::High,),
            Some(false)
        );
        assert_eq!(
            provider
                .supports_reasoning_effort(&ModelRef::new("12th/gpt-5.5"), ReasoningEffort::Off,),
            Some(true)
        );
        assert_eq!(
            provider
                .supports_reasoning_effort(&ModelRef::new("12th/missing"), ReasoningEffort::Low,),
            None
        );
        Ok(())
    }

    #[test]
    fn router_effort_capability_uses_first_claiming_provider() -> Result<(), ProviderError> {
        let first = provider()?;
        let second = provider()?.with_model_reasoning_variants([(
            "claude-opus-4-8".to_string(),
            vec!["high".to_string()],
        )]);
        let router = ProviderRouter::new()
            .with(Arc::new(first))
            .with(Arc::new(second));
        assert_eq!(
            router.supports_reasoning_effort(
                &ModelRef::new("12th/claude-opus-4-8"),
                ReasoningEffort::Low,
            ),
            Some(true),
            "later claiming routes must not override first-match capability"
        );
        Ok(())
    }
    /// Providers without optional metadata still derive effort support from capabilities.
    #[test]
    fn provider_without_metadata_uses_general_reasoning_capability() {
        let provider = DevProvider::new();
        assert_eq!(
            Provider::reasoning_default(&provider, &ModelRef::new("hya/offline")),
            None
        );
        assert_eq!(
            Provider::supports_reasoning_effort(
                &provider,
                &ModelRef::new("hya/offline"),
                ReasoningEffort::Low,
            ),
            Some(false)
        );
    }
}
