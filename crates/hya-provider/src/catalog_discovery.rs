//! Bounded startup model-catalog discovery for declared provider routes.
//!
//! This module owns the bounded request loop, URL checks, response limits, and
//! failure classification. Each [`Protocol`] supplies its model-list URL,
//! pagination, headers, and row parsing.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
#[cfg(feature = "http-client")]
use std::sync::OnceLock;
#[cfg(feature = "http-client")]
use std::time::Duration;

#[cfg(feature = "http-client")]
use futures::StreamExt as _;
#[cfg(feature = "http-client")]
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use thiserror::Error;

#[cfg(feature = "http-client")]
use crate::RequestPurpose;
use crate::{Protocol, RouteCredential};

#[cfg(feature = "http-client")]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(feature = "http-client")]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(feature = "http-client")]
const MAX_BODY_BYTES: usize = 1024 * 1024;
#[cfg(feature = "http-client")]
const MAX_PAGES: usize = 8;
#[cfg(feature = "http-client")]
const MAX_MODELS: usize = 2_000;

/// Presence of authentication material on a discovery request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthPresence {
    /// A non-empty Hya credential was attached.
    Credentialed,
    /// No credential was attached.
    Unauthenticated,
}

/// Input to one provider-local catalog discovery operation.
pub struct CatalogDiscoveryRequest {
    /// Hya provider id used for diagnostics only.
    pub provider_id: String,
    /// Protocol of the provider's kind.
    pub protocol: Arc<dyn Protocol>,
    /// Hya-configured provider API root.
    pub base_url: String,
    /// Hya credential, when the provider has one.
    pub credential: Option<RouteCredential>,
    headers: BTreeMap<String, String>,
}

impl CatalogDiscoveryRequest {
    /// Construct a discovery request from a provider declaration. A
    /// credential with an empty token counts as none.
    #[must_use]
    pub fn new(
        provider_id: impl Into<String>,
        protocol: Arc<dyn Protocol>,
        base_url: impl Into<String>,
        credential: Option<RouteCredential>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            protocol,
            base_url: base_url.into(),
            credential: credential.filter(|credential| !credential.token().is_empty()),
            headers: BTreeMap::new(),
        }
    }

    /// Add provider-level headers to the catalog request.
    #[must_use]
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }
}

/// One normalized model returned by a provider catalog endpoint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveredModel {
    /// Provider-owned model id with surrounding whitespace removed.
    pub id: String,
    /// Provider-suggested default reasoning effort, when present.
    pub reasoning_default: Option<String>,
    /// Supported reasoning effort labels for this model.
    pub reasoning_variants: Vec<String>,
    /// Human-readable name when the catalog publishes one (`display_name`,
    /// `displayName`, or an OpenRouter-style `name`).
    pub display_name: Option<String>,
    /// Advertised context window in tokens (`context_length`,
    /// `context_window`, or Google `inputTokenLimit`), when published.
    pub context_limit: Option<u32>,
    /// Advertised max output tokens (`max_output_tokens`,
    /// `top_provider.max_completion_tokens`, or Google `outputTokenLimit`).
    pub output_limit: Option<u32>,
    /// Whether tools are advertised.
    pub tools: Option<bool>,
    /// Whether image input is advertised.
    pub image_input: Option<bool>,
    /// Pricing in USD per million tokens.
    pub cost: Option<crate::ModelCost>,
}

/// Read the first non-empty string among `keys`.
fn first_string(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
            .map(str::to_string)
    })
}

/// Read the first positive `u32` token count among `keys` (dotted paths
/// descend one nested object).
fn first_limit(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        let value = match key.split_once('.') {
            Some((outer, inner)) => object.get(outer)?.get(inner)?,
            None => object.get(*key)?,
        };
        value
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0)
    })
}

/// Display-name keys of a model row: `name` included (OpenAI-style lists).
pub const NAME_KEYS: &[&str] = &["display_name", "displayName", "name"];
/// Display-name keys where `name` is an id or resource name, not a label.
pub const LABEL_KEYS: &[&str] = &["display_name", "displayName"];

/// Display name and token limits published next to one catalog row.
#[must_use]
pub fn row_metadata(
    object: &serde_json::Map<String, Value>,
    name_keys: &[&str],
) -> (Option<String>, Option<u32>, Option<u32>) {
    let display_name = first_string(object, name_keys);
    let context = first_limit(
        object,
        &[
            "context_length",
            "context_window",
            "max_context_length",
            "inputTokenLimit",
            "input_token_limit",
        ],
    );
    let output = first_limit(
        object,
        &[
            "max_output_tokens",
            "max_completion_tokens",
            "top_provider.max_completion_tokens",
            "outputTokenLimit",
            "output_token_limit",
        ],
    );
    (display_name, context, output)
}

/// Reasoning default and variants a model row publishes.
pub type RowReasoning = fn(&serde_json::Map<String, Value>) -> (Option<String>, Vec<String>);

/// Shape of an id-keyed model list (`{"data": [{"id": …}, …]}` and kin).
pub struct RowShape {
    /// Keys that may hold the row array; the first present one is used.
    pub arrays: &'static [&'static str],
    /// Keys that may hold the row id; the first present one is used.
    pub ids: &'static [&'static str],
    /// Display-name keys ([`NAME_KEYS`] or [`LABEL_KEYS`]).
    pub names: &'static [&'static str],
    /// Whether a bare string row is a model id.
    pub string_rows: bool,
    /// Reasoning default and variants published on a row.
    pub reasoning: RowReasoning,
}

impl RowShape {
    /// OpenAI-compatible `{"data": [{"id": …}]}` without reasoning metadata.
    pub const DATA: Self = Self {
        arrays: &["data"],
        ids: &["id"],
        names: NAME_KEYS,
        string_rows: false,
        reasoning: |_| (None, Vec::new()),
    };
}

fn first_present<'a>(
    object: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    keys.iter().find_map(|key| object.get(*key))
}

/// Parse the rows of an id-keyed model list.
///
/// # Errors
/// [`CatalogFailure::Schema`] when the payload does not have `shape`.
pub fn parse_rows(
    payload: &Value,
    shape: &RowShape,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    let array = payload
        .as_object()
        .and_then(|object| first_present(object, shape.arrays))
        .and_then(Value::as_array)
        .ok_or(CatalogFailure::Schema)?;
    let mut models = Vec::new();
    for row in array {
        if shape.string_rows
            && let Some(id) = row.as_str()
        {
            models.push(DiscoveredModel {
                id: id.to_string(),
                ..DiscoveredModel::default()
            });
            continue;
        }
        let object = row.as_object().ok_or(CatalogFailure::Schema)?;
        let id = first_present(object, shape.ids)
            .and_then(Value::as_str)
            .ok_or(CatalogFailure::Schema)?;
        let (reasoning_default, reasoning_variants) = (shape.reasoning)(object);
        let (display_name, context_limit, output_limit) = row_metadata(object, shape.names);
        models.push(DiscoveredModel {
            id: id.to_string(),
            reasoning_default,
            reasoning_variants,
            display_name: display_name.filter(|name| name.trim() != id.trim()),
            context_limit,
            output_limit,
            tools: object
                .get("tools")
                .and_then(Value::as_bool)
                .or_else(|| object.get("tool_call").and_then(Value::as_bool))
                .or_else(|| {
                    object
                        .get("supported_parameters")?
                        .as_array()
                        .map(|keys| keys.iter().any(|key| key.as_str() == Some("tools")))
                }),
            image_input: object
                .get("image_input")
                .and_then(Value::as_bool)
                .or_else(|| {
                    object
                        .get("architecture")?
                        .get("input_modalities")?
                        .as_array()
                        .map(|inputs| inputs.iter().any(|input| input.as_str() == Some("image")))
                }),
            cost: object
                .get("cost")
                .and_then(|cost| serde_json::from_value(cost.clone()).ok())
                .or_else(|| {
                    let price = object.get("pricing")?;
                    let per_million = |key| {
                        price
                            .get(key)?
                            .as_str()?
                            .parse::<f64>()
                            .ok()
                            .map(|v| v * 1_000_000.0)
                    };
                    Some(crate::ModelCost {
                        input: per_million("prompt")?,
                        output: per_million("completion")?,
                        cache_read: per_million("input_cache_read"),
                        cache_write: per_million("input_cache_write"),
                    })
                }),
        });
    }
    Ok(models)
}

/// Parse one catalog page with `protocol` and normalize its model ids.
///
/// Public for deterministic fixture tests; network requests and pagination
/// remain owned by [`discover_models`].
pub fn parse_catalog_payload(
    protocol: &dyn Protocol,
    payload: &Value,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    protocol.parse_models(payload).map(normalize_models)
}

fn normalize_models(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter_map(|mut model| {
            let trimmed = model.id.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return None;
            }
            if !seen.insert(trimmed.to_string()) {
                return None;
            }
            model.id = trimmed.to_string();
            Some(model)
        })
        .collect()
}

/// Safe bounded reason that a provider catalog could not be used.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum CatalogFailure {
    /// Provider URL syntax or scheme is not supported.
    #[error("invalid provider URL")]
    InvalidUrl,
    /// Provider URL contains userinfo or another rejected URL component.
    #[error("unsafe provider URL")]
    UnsafeUrl,
    /// A redirect response was rejected before credentials could be forwarded.
    #[error("provider catalog redirected")]
    Redirect,
    /// Network transport failed before a complete response was received.
    #[error("provider catalog transport failed")]
    Transport,
    /// Provider response exceeded the bounded request deadline.
    #[error("provider catalog timed out")]
    Timeout,
    /// Provider returned a non-success status other than auth rejection.
    #[error("provider catalog returned HTTP {status}")]
    HttpStatus {
        /// Numeric response status.
        status: u16,
    },
    /// Provider response exceeded the one-megabyte page limit.
    #[error("provider catalog response too large")]
    BodyTooLarge,
    /// Provider response was not valid JSON.
    #[error("provider catalog response was not valid JSON")]
    Decode,
    /// Provider response did not match its declared protocol shape.
    #[error("provider catalog response schema was incompatible")]
    Schema,
    /// Pagination cursor was malformed, repeated, or exceeded the bound.
    #[error("provider catalog pagination exceeded bounds")]
    PaginationLimit,
}

/// Typed result of one provider catalog request sequence.
pub enum ProviderDiscoveryOutcome {
    /// At least one normalized provider model was discovered.
    Discovered {
        /// Normalized model rows in provider response order.
        models: Vec<DiscoveredModel>,
        /// Authentication state for the request sequence.
        auth: AuthPresence,
    },
    /// A valid provider response contained no usable model rows.
    Empty {
        /// Authentication state for the request sequence.
        auth: AuthPresence,
    },
    /// An unauthenticated provider endpoint required credentials.
    AuthRequired,
    /// A supplied Hya credential was rejected by the endpoint.
    AuthRejected,
    /// The provider's response or transport failed safely.
    Failed {
        /// Bounded failure class; no response body is retained.
        error: CatalogFailure,
    },
    /// Hya has no safe adapter for this provider kind.
    Unsupported {
        /// Declared kind with no adapter.
        kind: String,
    },
}

#[cfg(feature = "http-client")]
fn http_discovery_client() -> Result<&'static reqwest::Client, CatalogFailure> {
    static CLIENT: OnceLock<Result<reqwest::Client, ()>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // Plain HTTP endpoints never perform a TLS handshake; supply an empty
            // root store so reqwest never reads `/etc/ssl/certs/ca-certificates.crt`.
            let provider = rustls::crypto::CryptoProvider::get_default()
                .cloned()
                .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
            let tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(rustls::ALL_VERSIONS)
                .map_err(|_| ())?
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .use_preconfigured_tls(tls)
                .build()
                .map_err(|_| ())
        })
        .as_ref()
        .map_err(|()| CatalogFailure::Transport)
}

#[cfg(feature = "http-client")]
fn https_discovery_client() -> Result<&'static reqwest::Client, CatalogFailure> {
    static CLIENT: OnceLock<Result<reqwest::Client, ()>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let tls = crate::http::shared_tls().map_err(|_| ())?.clone();
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .use_preconfigured_tls(tls)
                .build()
                .map_err(|_| ())
        })
        .as_ref()
        .map_err(|()| CatalogFailure::Transport)
}

/// Discover models from one declared provider using bounded HTTP semantics.
#[cfg(feature = "http-client")]
pub async fn discover_models(request: CatalogDiscoveryRequest) -> ProviderDiscoveryOutcome {
    let protocol = request.protocol.as_ref();
    let auth = if request.credential.is_some() {
        AuthPresence::Credentialed
    } else {
        AuthPresence::Unauthenticated
    };
    let endpoint = match protocol
        .models_url(&request.base_url)
        .and_then(|url| checked_url(&url).map(String::from))
    {
        Ok(endpoint) => endpoint,
        Err(error) => return ProviderDiscoveryOutcome::Failed { error },
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("accept"),
        HeaderValue::from_static("application/json"),
    );
    let mut auth_headers =
        protocol.auth_headers(request.credential.as_ref(), RequestPurpose::Catalog, None);
    auth_headers.extend(
        request
            .headers
            .into_iter()
            .map(|(name, value)| crate::RequestHeader::new(name, value, true)),
    );
    if crate::http::insert_headers(&mut headers, auth_headers).is_err() {
        return ProviderDiscoveryOutcome::Failed {
            error: CatalogFailure::UnsafeUrl,
        };
    }
    let client = if endpoint.starts_with("http://") {
        http_discovery_client()
    } else {
        https_discovery_client()
    };
    let client = match client {
        Ok(client) => client,
        Err(error) => return ProviderDiscoveryOutcome::Failed { error },
    };

    let mut models = Vec::new();
    let mut cursor = None;
    let mut cursors = HashSet::new();
    for page in 0..MAX_PAGES {
        let url = match protocol
            .models_page_url(&endpoint, cursor.as_deref())
            .and_then(|url| checked_url(&url))
        {
            Ok(url) => url,
            Err(error) => return ProviderDiscoveryOutcome::Failed { error },
        };
        let response = match send_page(client, url, &headers).await {
            Ok(response) => response,
            Err(error) => {
                return classify_failure(error, auth);
            }
        };
        let payload: Value = match serde_json::from_slice(&response) {
            Ok(payload) => payload,
            Err(_) => {
                return ProviderDiscoveryOutcome::Failed {
                    error: CatalogFailure::Decode,
                };
            }
        };
        let page_models = match parse_catalog_payload(protocol, &payload) {
            Ok(models) => models,
            Err(error) => return ProviderDiscoveryOutcome::Failed { error },
        };
        models.extend(page_models);
        if models.len() > MAX_MODELS {
            return ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::PaginationLimit,
            };
        }
        let next = match protocol.models_next_cursor(&payload) {
            Ok(next) => next,
            Err(error) => return ProviderDiscoveryOutcome::Failed { error },
        };
        let Some(next) = next else {
            let models = normalize_models(models);
            return if models.is_empty() {
                ProviderDiscoveryOutcome::Empty { auth }
            } else {
                ProviderDiscoveryOutcome::Discovered { models, auth }
            };
        };
        if page + 1 == MAX_PAGES || !cursors.insert(next.clone()) {
            return ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::PaginationLimit,
            };
        }
        cursor = Some(next);
    }
    ProviderDiscoveryOutcome::Failed {
        error: CatalogFailure::PaginationLimit,
    }
}

#[cfg(feature = "http-client")]
fn classify_failure(error: CatalogFailure, auth: AuthPresence) -> ProviderDiscoveryOutcome {
    match error {
        CatalogFailure::HttpStatus { status: 401 | 403 } => match auth {
            AuthPresence::Credentialed => ProviderDiscoveryOutcome::AuthRejected,
            AuthPresence::Unauthenticated => ProviderDiscoveryOutcome::AuthRequired,
        },
        error => ProviderDiscoveryOutcome::Failed { error },
    }
}

/// `<base>/models` (unless the path already ends in `/models`), after
/// dropping `strip_suffix` from the path; query and fragment are cleared.
///
/// # Errors
/// [`CatalogFailure::InvalidUrl`] when `base` is not a URL.
pub fn models_resource_url(
    base: &str,
    strip_suffix: Option<&str>,
) -> Result<url::Url, CatalogFailure> {
    let mut url = url::Url::parse(base).map_err(|_| CatalogFailure::InvalidUrl)?;
    let mut path = url.path().trim_end_matches('/').to_string();
    if let Some(suffix) = strip_suffix
        && path.ends_with(suffix)
    {
        path.truncate(path.len() - suffix.len());
    }
    if !path.ends_with("/models") {
        path = if path.is_empty() {
            "/models".to_string()
        } else {
            format!("{path}/models")
        };
        url.set_path(&path);
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// `url` with `key=value` appended to its query.
///
/// # Errors
/// [`CatalogFailure::InvalidUrl`] when `url` is not a URL.
pub fn append_query(url: &str, key: &str, value: &str) -> Result<String, CatalogFailure> {
    let mut url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    url.query_pairs_mut().append_pair(key, value);
    Ok(url.into())
}

/// Parse a protocol-built URL and reject non-HTTP schemes and userinfo.
#[cfg(feature = "http-client")]
fn checked_url(url: &str) -> Result<url::Url, CatalogFailure> {
    let url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(CatalogFailure::InvalidUrl);
    }
    if url.username() != "" || url.password().is_some() {
        return Err(CatalogFailure::UnsafeUrl);
    }
    Ok(url)
}

#[cfg(feature = "http-client")]
async fn send_page(
    client: &reqwest::Client,
    url: url::Url,
    headers: &HeaderMap,
) -> Result<Vec<u8>, CatalogFailure> {
    let response = client
        .get(url)
        .headers(headers.clone())
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                CatalogFailure::Timeout
            } else {
                CatalogFailure::Transport
            }
        })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(CatalogFailure::Redirect);
    }
    if !status.is_success() {
        return Err(CatalogFailure::HttpStatus {
            status: status.as_u16(),
        });
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err(CatalogFailure::BodyTooLarge);
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            if error.is_timeout() {
                CatalogFailure::Timeout
            } else {
                CatalogFailure::Transport
            }
        })?;
        if body.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(CatalogFailure::BodyTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(feature = "http-client")]
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn auth_status_split_follows_credential_presence() {
        assert!(matches!(
            classify_failure(
                CatalogFailure::HttpStatus { status: 401 },
                AuthPresence::Unauthenticated,
            ),
            ProviderDiscoveryOutcome::AuthRequired
        ));
        assert!(matches!(
            classify_failure(
                CatalogFailure::HttpStatus { status: 403 },
                AuthPresence::Credentialed,
            ),
            ProviderDiscoveryOutcome::AuthRejected
        ));
    }
}
