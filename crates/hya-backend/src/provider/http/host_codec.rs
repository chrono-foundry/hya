//! Host-only codecs used by negotiated providers. The HTTP route owns transport and credentials.

use std::collections::BTreeMap;

use bytes::Bytes;
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Event, Message, MessageId, ModelRef, SessionId, ToolSchema};
use reqwest::header::{HeaderMap, HeaderName};

use super::{ProviderError, ReasoningEffort, RouteCredential, header_value};
use crate::provider::{CatalogFailure, DiscoveredModel, ModelCompat, ProviderDiscoveryOutcome};

/// Which operation may use the route's credentials.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Streamed model completion.
    Completion,
    /// Native compact-window request.
    Compaction,
    /// Paginated model discovery.
    Catalog,
}

/// Request authority visible to a codec. Secret material stays with the transport.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Authority<'a> {
    /// Request class authorized by the route.
    pub purpose: Purpose,
    /// Whether the route has a credential.
    pub has_bearer: bool,
    /// Account identifier for the matching OAuth route.
    pub account_id: Option<&'a str>,
    /// Whether provider session headers must be suppressed.
    pub gateway_partition: bool,
}

impl<'a> Authority<'a> {
    pub(super) fn new(
        purpose: Purpose,
        credential: Option<&'a RouteCredential>,
        session_headers: bool,
    ) -> Self {
        Self {
            purpose,
            has_bearer: credential.is_some(),
            account_id: credential
                .filter(|_| session_headers)
                .and_then(|c| c.account_id.as_deref()),
            gateway_partition: !session_headers,
        }
    }
}

/// Encoded request body and header mutations. Header bindings reference the
/// active route credential, which can rotate between HTTP attempts.
pub struct Encoded {
    /// Same-origin upstream URL.
    pub url: String,
    /// Ordered JSON body slices.
    pub slices: Vec<Bytes>,
    /// Non-secret headers set by the codec.
    pub headers: Vec<(String, Vec<u8>)>,
    /// Header names and prefixes for the active bearer.
    pub bindings: Vec<(String, String)>,
}

impl Encoded {
    pub(super) fn body(&self) -> reqwest::Body {
        reqwest::Body::wrap_stream(futures::stream::iter(
            self.slices.clone().into_iter().map(Ok::<_, std::io::Error>),
        ))
    }

    pub(super) fn content_length(&self) -> usize {
        self.slices.iter().map(Bytes::len).sum()
    }

    pub(super) fn header_map(
        &self,
        base: &str,
        credential: Option<&RouteCredential>,
        session_headers: bool,
        extra: &BTreeMap<String, String>,
    ) -> Result<HeaderMap, ProviderError> {
        checked_url(base, &self.url)?;
        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            let name = codec_header_name(name)?;
            if session_headers || !session_header(name.as_str()) {
                let value = reqwest::header::HeaderValue::from_bytes(value)
                    .map_err(|_| ProviderError::Http("invalid codec header value".into()))?;
                headers.insert(name, value);
            }
        }
        for (name, prefix) in &self.bindings {
            let name = codec_header_name(name)?;
            if (session_headers || !session_header(name.as_str()))
                && let Some(credential) = credential
            {
                let value = format!("{prefix}{}", credential.token());
                headers.insert(
                    name,
                    header_value(&value, true, "invalid codec auth header value")?,
                );
            }
        }
        for (name, value) in extra {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ProviderError::Http("invalid request header name".into()))?;
            headers.insert(
                name,
                header_value(value, true, "invalid request header value")?,
            );
        }
        Ok(headers)
    }
}

fn codec_header_name(name: &str) -> Result<HeaderName, ProviderError> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| ProviderError::Http("invalid codec header name".into()))?;
    if matches!(
        name.as_str(),
        "host" | "connection" | "transfer-encoding" | "content-length" | "proxy-authorization"
    ) {
        return Err(ProviderError::Http(format!(
            "codec cannot set transport header {name}"
        )));
    }
    Ok(name)
}

fn session_header(name: &str) -> bool {
    name == "chatgpt-account-id"
        || name == "originator"
        || name == "session_id"
        || name.starts_with("x-xai-")
        || name.starts_with("x-grok-")
}

/// Keep secret headers on the configured upstream origin.
fn checked_url(base: &str, url: &str) -> Result<reqwest::Url, ProviderError> {
    let error =
        || ProviderError::Http("codec URL is outside the configured upstream origin".into());
    let base = reqwest::Url::parse(base).map_err(|_| error())?;
    let url = reqwest::Url::parse(url).map_err(|_| error())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.origin() != base.origin()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(error());
    }
    Ok(url)
}

/// Borrowed request buffers and the invalidation computed by the round builder.
pub struct EncodeInput<'a> {
    /// Configured upstream HTTP base.
    pub base_url: &'a str,
    /// Selected bare upstream model.
    pub model: &'a ModelRef,
    /// Session associated with the completion.
    pub session: Option<SessionId>,
    /// Route credential scope.
    pub authority: Authority<'a>,
    /// Shared normalized transcript.
    pub messages: &'a [Message],
    /// Top-level system instructions.
    pub system: Option<&'a str>,
    /// Tool schemas offered in the round.
    pub tools: &'a [ToolSchema],
    /// Model maximum output tokens.
    pub output_limit: Option<u32>,
    /// Route-clamped requested output tokens.
    pub max_output_tokens: Option<u32>,
    /// Requested sampling temperature.
    pub temperature: Option<f32>,
    /// Resolved effort for this attempt.
    pub reasoning: Option<ReasoningEffort>,
    /// Whether the model accepts images.
    pub images: bool,
    /// Whether to apply prompt caching.
    pub prompt_cache: bool,
    /// Effective model-specific wire options.
    pub compat: &'a ModelCompat,
    /// Leading messages retained across revisions.
    pub unchanged_messages: usize,
    /// Stable tool revision, or unknown for a hook-modified list.
    pub tool_revision: Option<u64>,
}

/// Per-route, turn-local state. Dropping it releases the bundle encoder.
pub trait HostEncoder: Send + Sync {
    /// Emit the upstream request and update the encoder state.
    fn encode<'a>(
        &'a mut self,
        input: EncodeInput<'a>,
    ) -> BoxFuture<'a, Result<Encoded, ProviderError>>;
}

/// Complete SSE data payloads concatenated in a single buffer.
#[derive(Default)]
pub struct SseRead {
    /// Concatenated UTF-8 data bytes.
    pub data: Vec<u8>,
    /// Half-open ranges in the data buffer.
    pub frames: Vec<std::ops::Range<usize>>,
}

/// One established stream's async decoder.
pub trait HostDecoder: Send {
    /// Process one upstream read or EOF. Append events preceding any error.
    fn read<'a>(
        &'a mut self,
        read: SseRead,
        eof: bool,
        events: &'a mut Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ProviderError>>;
}

/// One normalized catalog page: its models and the next cursor, if any.
pub type CatalogPage = (Vec<DiscoveredModel>, Option<String>);

/// Wire operations used by the host HTTP route and catalog transport.
pub trait HostProtocol: Send + Sync {
    /// Static reasoning effort labels in display order.
    fn reasoning_variant_labels(&self) -> &[String];
    /// Create a fresh encoder for a turn and route.
    fn encoder(&self) -> Box<dyn HostEncoder>;
    /// Open an event decoder for one model message.
    fn decoder<'a>(
        &'a self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> BoxFuture<'a, Result<Box<dyn HostDecoder>, ProviderError>>;
    /// Build the native compact request when supported.
    fn compact_request<'a>(
        &'a self,
        input: EncodeInput<'a>,
    ) -> BoxFuture<'a, Result<Option<Encoded>, ProviderError>>;
    /// Return persisted input items from a successful compact response.
    fn compact_reply<'a>(
        &'a self,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<serde_json::Value>, ProviderError>>;
    /// Build the upstream GET for the initial or next page.
    fn catalog_request<'a>(
        &'a self,
        base_url: &'a str,
        endpoint: Option<&'a str>,
        cursor: Option<&'a str>,
        authority: Authority<'a>,
    ) -> BoxFuture<'a, Result<Encoded, ProviderError>>;
    /// Normalize a page and return the next cursor, if any.
    fn catalog_parse<'a>(
        &'a self,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<CatalogPage, ProviderError>>;
}

/// Discover models through the async codec and host-owned GET transport.
/// Bound pagination, response size and origin just as for ABI v2 discovery.
pub async fn discover(
    codec: &dyn HostProtocol,
    base: &str,
    credential: Option<RouteCredential>,
    extra: &BTreeMap<String, String>,
) -> ProviderDiscoveryOutcome {
    use crate::provider::AuthPresence;
    use futures::StreamExt as _;
    use std::collections::HashSet;
    use std::time::Duration;

    let auth = if credential.is_some() {
        AuthPresence::Credentialed
    } else {
        AuthPresence::Unauthenticated
    };
    let authority = Authority::new(Purpose::Catalog, credential.as_ref(), true);
    let result = async {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| CatalogFailure::Transport)?;
        let mut models = Vec::new();
        let mut endpoint = None;
        let mut cursor = None;
        let mut cursors = HashSet::new();
        let mut ids = HashSet::new();
        for _ in 0..8 {
            let request = codec
                .catalog_request(base, endpoint.as_deref(), cursor.as_deref(), authority)
                .await
                .map_err(|_| CatalogFailure::Schema)?;
            let headers = request
                .header_map(base, credential.as_ref(), true, extra)
                .map_err(|_| CatalogFailure::UnsafeUrl)?;
            let url = checked_url(base, &request.url).map_err(|_| CatalogFailure::UnsafeUrl)?;
            endpoint.get_or_insert(request.url);
            let reply = client
                .get(url)
                .header("accept", "application/json")
                .headers(headers)
                .send()
                .await
                .map_err(catalog_transport_error)?;
            let status = reply.status();
            if status.is_redirection() {
                return Err(CatalogFailure::Redirect);
            }
            if !status.is_success() {
                return Err(CatalogFailure::HttpStatus {
                    status: status.as_u16(),
                });
            }
            let mut payload = Vec::new();
            let mut chunks = reply.bytes_stream();
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk.map_err(catalog_transport_error)?;
                if payload.len() + chunk.len() > 1024 * 1024 {
                    return Err(CatalogFailure::BodyTooLarge);
                }
                payload.extend_from_slice(&chunk);
            }
            let (page, next) = codec
                .catalog_parse(payload)
                .await
                .map_err(|_| CatalogFailure::Decode)?;
            for mut model in page {
                model.id = model.id.trim().to_owned();
                if !model.id.is_empty() && ids.insert(model.id.clone()) {
                    models.push(model);
                }
            }
            if models.len() > 2_000 {
                return Err(CatalogFailure::PaginationLimit);
            }
            let Some(next) = next else {
                return Ok(models);
            };
            if !cursors.insert(next.clone()) {
                return Err(CatalogFailure::PaginationLimit);
            }
            cursor = Some(next);
        }
        Err(CatalogFailure::PaginationLimit)
    }
    .await;
    match result {
        Ok(models) if models.is_empty() => ProviderDiscoveryOutcome::Empty { auth },
        Ok(models) => ProviderDiscoveryOutcome::Discovered { models, auth },
        Err(CatalogFailure::HttpStatus { status: 401 | 403 }) => match auth {
            AuthPresence::Credentialed => ProviderDiscoveryOutcome::AuthRejected,
            AuthPresence::Unauthenticated => ProviderDiscoveryOutcome::AuthRequired,
        },
        Err(error) => ProviderDiscoveryOutcome::Failed { error },
    }
}

fn catalog_transport_error(error: reqwest::Error) -> CatalogFailure {
    if error.is_timeout() {
        CatalogFailure::Timeout
    } else {
        CatalogFailure::Transport
    }
}
