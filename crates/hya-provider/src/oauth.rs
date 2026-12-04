//! OAuth credentials and the login/refresh flow a provider kind may supply.
//!
//! The host stores credentials and runs the single-flight refresh; a flow
//! only talks to its OAuth endpoints.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
#[cfg(feature = "http-client")]
use futures::StreamExt as _;
use thiserror::Error;

/// Maximum OAuth HTTP response body accepted from an upstream authorization
/// server (1 MiB). Prevents an abusive upstream from exhausting memory.
#[cfg(feature = "http-client")]
const MAX_OAUTH_RESPONSE_BYTES: usize = 1024 * 1024;

/// OAuth credential bundle stored in the host's `auth.json`.
///
/// Implements a manual [`fmt::Debug`] that redacts secret token fields so
/// credentials cannot leak into logs, panics, or error diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthCredential {
    /// OAuth type of the flow that produced this bundle (`openai-codex`, …).
    pub oauth_type: String,
    /// Issued OAuth client id to reuse for this credential.
    pub client_id: Option<String>,
    /// Short-lived bearer access token for API calls.
    pub access_token: String,
    /// Long-lived refresh token used to mint new access tokens.
    pub refresh_token: String,
    /// RFC3339 UTC timestamp when the access token expires.
    pub expires_at: String,
    /// Account id from token claims, when known.
    pub account_id: Option<String>,
    /// OpenID id_token (not used as the API bearer).
    pub id_token: Option<String>,
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthCredential")
            .field("oauth_type", &self.oauth_type)
            .field("client_id", &self.client_id)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("account_id", &self.account_id)
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Errors from OAuth login, refresh, or credential loading.
#[derive(Debug, Error)]
pub enum OAuthError {
    /// Stored credentials are missing, expired, or revoked; user must re-login.
    #[error(
        "OAuth credentials for provider '{provider}' require re-login ({reason}). Run: hya oauth login --provider {provider} --type {oauth_type}"
    )]
    NeedsLogin {
        /// Config/auth provider id.
        provider: String,
        /// Canonical OAuth type string for the re-login command line.
        oauth_type: String,
        /// Short reason shown in the error message.
        reason: String,
    },
    /// Stored credential's `oauth_type` changed after this route was built;
    /// refusing cross-issuer token transmission until routes reload.
    #[error(
        "OAuth credential type for provider '{provider}' changed from '{expected}' to '{actual}'; reload provider routes before refreshing"
    )]
    TypeMismatch {
        /// Config/auth provider id.
        provider: String,
        /// OAuth type bound to the active route / flow.
        expected: String,
        /// OAuth type currently stored on disk.
        actual: String,
    },
    /// Token is valid but the subscription cannot call the API.
    #[error(
        "provider '{provider}' OAuth grant is valid but not entitled for API access ({detail}). Re-login will not help; use an API key path or upgrade the subscription."
    )]
    Entitlement {
        /// Provider id that failed entitlement checks.
        provider: String,
        /// Upstream detail describing the entitlement failure.
        detail: String,
    },
    /// HTTP/transport failure talking to the OAuth or catalog endpoint.
    #[error("OAuth network error: {0}")]
    Network(String),
    /// Unexpected OAuth protocol response or missing fields.
    #[error("OAuth protocol error: {0}")]
    Protocol(String),
    /// Interactive flow or network wait exceeded the configured timeout.
    #[error("OAuth timed out: {0}")]
    Timeout(String),
    /// Local filesystem failure while reading/writing auth or config.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Config path or YAML update failure (non-network).
    #[error("config error: {0}")]
    Config(String),
}

impl OAuthError {
    /// Build a re-login error for `oauth_type`.
    pub fn needs_login(
        provider: impl Into<String>,
        oauth_type: &str,
        reason: impl Into<String>,
    ) -> Self {
        Self::NeedsLogin {
            provider: provider.into(),
            oauth_type: oauth_type.to_string(),
            reason: reason.into(),
        }
    }
}

/// Result of one host-executed OAuth HTTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthHttpResponse {
    /// HTTP status code (e.g. `200`, `400`, `403`).
    pub status: u16,
    /// Bounded UTF-8 response body text.
    pub body: String,
}

/// Host-provided HTTP transport for OAuth flows ([`ProviderAuthFlow`]).
///
/// The host owns the TLS stack and `reqwest::Client` so provider `cdylib`
/// bundles do not each link a duplicate `reqwest` + `rustls` stack.
#[async_trait]
pub trait OAuthHttpClient: Send + Sync {
    /// Send an `application/x-www-form-urlencoded` POST with `Accept: application/json`.
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<OAuthHttpResponse, OAuthError>;

    /// Send an `application/json` POST with `Accept: application/json`.
    async fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<OAuthHttpResponse, OAuthError>;
}

/// Host [`OAuthHttpClient`] backed by `reqwest` (30 s timeout, no redirects,
/// bounded response body).
#[cfg(feature = "http-client")]
pub struct ReqwestOAuthHttpClient {
    client: reqwest::Client,
}

#[cfg(feature = "http-client")]
impl ReqwestOAuthHttpClient {
    /// Build a new OAuth HTTP client (30 s timeout, redirects disabled).
    ///
    /// # Errors
    /// [`OAuthError::Network`] when the underlying HTTP client cannot be built.
    pub fn new() -> Result<Self, OAuthError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| OAuthError::Network(e.to_string()))?;
        Ok(Self { client })
    }

    async fn read_bounded(resp: reqwest::Response) -> Result<OAuthHttpResponse, OAuthError> {
        let status = resp.status().as_u16();
        let mut bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| OAuthError::Network(e.to_string()))?;
            if bytes.len().saturating_add(chunk.len()) > MAX_OAUTH_RESPONSE_BYTES {
                return Err(OAuthError::Protocol(format!(
                    "OAuth upstream response exceeded {MAX_OAUTH_RESPONSE_BYTES} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        Ok(OAuthHttpResponse { status, body })
    }
}

#[cfg(feature = "http-client")]
#[async_trait]
impl OAuthHttpClient for ReqwestOAuthHttpClient {
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<OAuthHttpResponse, OAuthError> {
        let resp = self
            .client
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(form)
            .send()
            .await
            .map_err(|e| OAuthError::Network(e.to_string()))?;
        Self::read_bounded(resp).await
    }

    async fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<OAuthHttpResponse, OAuthError> {
        let resp = self
            .client
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
            .map_err(|e| OAuthError::Network(e.to_string()))?;
        Self::read_bounded(resp).await
    }
}

/// Options of one interactive login.
#[derive(Clone, Debug)]
pub struct OAuthLoginRequest {
    /// Issued client id from the provider's previous credential of this type.
    pub client_id: Option<String>,
    /// Email saved from the selected account's ID token.
    pub login_hint: Option<String>,
    /// ID token from the selected signed-in account. Only for the browser URL.
    pub id_token_hint: Option<secrecy::SecretString>,
    /// Use a localhost callback instead of the flow's default (`--loopback`).
    pub loopback: bool,
    /// `--browser` (`Some(true)`) or `--no-browser` (`Some(false)`); `None`
    /// lets the flow pick its default.
    pub browser: Option<bool>,
    /// Overall deadline of the interactive flow.
    pub timeout: Duration,
}

/// Login and refresh for one OAuth type.
#[async_trait]
pub trait ProviderAuthFlow: Send + Sync {
    /// OAuth type id (`--type` value and the stored `oauth_type`).
    fn oauth_type(&self) -> &str;
    /// Inference base URL a login writes when none is given.
    fn default_base_url(&self) -> &str;
    /// Model id shown after login when the catalog preview is empty.
    fn default_model(&self) -> &str;
    /// Whether the flow accepts `--loopback`.
    fn supports_loopback(&self) -> bool {
        false
    }
    /// Whether this flow supports revoking a saved renewable session.
    fn supports_revoke(&self) -> bool {
        false
    }
    /// Revoke a saved renewable session.
    async fn revoke(
        &self,
        _credential: &OAuthCredential,
        _http: Arc<dyn OAuthHttpClient>,
    ) -> Result<(), OAuthError> {
        Err(OAuthError::Protocol(
            "OAuth revocation is unsupported".into(),
        ))
    }
    /// Run the interactive login using `http` and return the new credential.
    async fn login(
        &self,
        request: OAuthLoginRequest,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError>;
    /// Mint a fresh credential from `credential`'s refresh token using `http`.
    async fn refresh(
        &self,
        credential: &OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_credential_debug_redacts_all_secret_tokens() {
        let cred = OAuthCredential {
            oauth_type: "openai-codex".into(),
            client_id: Some("client-123".into()),
            access_token: "secret-access-token-xyz".into(),
            refresh_token: "secret-refresh-token-abc".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            account_id: Some("acct-123".into()),
            id_token: Some("secret-id-token-jwt".into()),
        };
        let rendered = format!("{cred:?}");
        assert!(rendered.contains("openai-codex"), "{rendered}");
        assert!(rendered.contains("acct-123"), "{rendered}");
        assert!(rendered.contains("client-123"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        assert!(!rendered.contains("secret-access-token-xyz"), "{rendered}");
        assert!(!rendered.contains("secret-refresh-token-abc"), "{rendered}");
        assert!(!rendered.contains("secret-id-token-jwt"), "{rendered}");
    }
}
