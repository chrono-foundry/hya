//! Multi-language process model providers over JSON-RPC 2.0 stdio.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream;
use hya_native_v3_wire::domain::{Event, MessageId, ModelRef, SessionId};
use secrecy::ExposeSecret as _;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::plugin::messages::{
    ProviderAuthWire, ProviderCatalogErrorKindWire, ProviderCredentialWire,
    ProviderDiscoveredModelWire, ProviderKindInfo, ProviderModelsErrorWire, ProviderModelsParams,
    ProviderModelsResult, ProviderOAuthErrorKindWire, ProviderOAuthErrorWire,
    ProviderOAuthExchangeParams, ProviderOAuthInfo, ProviderOAuthRefreshParams,
    ProviderOAuthResult, ProviderOAuthRevokeParams, ProviderOAuthStartParams,
    ProviderStreamStartParams, ProviderWireError, ProviderWireErrorKind, ReasoningReplayWire,
};
use crate::plugin::{PluginConn, PluginError, ProviderStreamFrame, ProviderStreamHandle};
use crate::provider::http::{
    AccountLister, AccountRefresher, AccountResolver, AuthRefresher, CredentialResolver,
    ModelLimitOverride, ModelMetadata, ResolvedAccount, RetryConfig, retry_delay,
};
use crate::provider::router::BatchEventStream;
use crate::provider::{
    AuthPresence, Capabilities, CatalogFailure, CompletionRequest, Decoder, DiscoveredModel,
    EventStream, ModelCatalogSource, ModelCompat, ModelCost, OAuthCredential, OAuthError,
    OAuthHttpClient, OAuthLoginRequest, Protocol, Provider, ProviderAccountCandidate,
    ProviderAuthFlow, ProviderDiscoveryOutcome, ProviderError, ProviderModel, ReasoningEffort,
    ReasoningReplayPolicy, RouteCredential,
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const OAUTH_RPC_TIMEOUT: Duration = Duration::from_secs(60);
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

    #[must_use]
    pub fn auth_flow(&self) -> Option<Arc<dyn ProviderAuthFlow>> {
        self.info.oauth.clone().map(|info| {
            Arc::new(ProcessProviderAuthFlow {
                conn: Arc::clone(&self.conn),
                _owner: self._owner.clone(),
                info,
            }) as Arc<dyn ProviderAuthFlow>
        })
    }

    pub(crate) async fn call_models(
        &self,
        provider_id: &str,
        route_kind: Option<&str>,
        base_url: &str,
        credential: Option<RouteCredential>,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<ProviderModelsResult, CatalogFailure> {
        let params = ProviderModelsParams {
            kind: route_kind.unwrap_or(self.kind()).to_owned(),
            provider_id: provider_id.to_owned(),
            base_url: base_url.trim_end_matches('/').to_owned(),
            credential: credential.filter(|c| !c.token().is_empty()).map(|c| {
                ProviderCredentialWire {
                    token: c.token().to_owned(),
                    account_id: c.account_id,
                    oauth_type: c.oauth_type,
                }
            }),
            headers: headers.clone(),
        };
        match self.conn.call_provider_models(params, timeout).await {
            Ok(res) => Ok(res),
            Err(PluginError::Timeout { .. }) => Err(CatalogFailure::Timeout),
            Err(_) => Err(CatalogFailure::Transport),
        }
    }

    pub async fn discover(
        &self,
        provider_id: &str,
        route_kind: Option<&str>,
        base_url: &str,
        credential: Option<RouteCredential>,
        headers: &BTreeMap<String, String>,
    ) -> ProviderDiscoveryOutcome {
        let res = match self
            .call_models(
                provider_id,
                route_kind,
                base_url,
                credential,
                headers,
                DISCOVERY_TIMEOUT,
            )
            .await
        {
            Ok(res) => res,
            Err(error) => return ProviderDiscoveryOutcome::Failed { error },
        };
        classify_discovery_result(res)
    }
}

struct ProcessProviderAuthFlow {
    conn: Arc<PluginConn>,
    _owner: Option<Arc<dyn Any + Send + Sync>>,
    info: ProviderOAuthInfo,
}

impl ProcessProviderAuthFlow {
    fn map_plugin_err(err: PluginError) -> OAuthError {
        match err {
            PluginError::Timeout { .. } => OAuthError::Timeout(err.to_string()),
            other => OAuthError::Protocol(other.to_string()),
        }
    }

    fn map_oauth_result(&self, res: ProviderOAuthResult) -> Result<OAuthCredential, OAuthError> {
        if let Some(err) = res.error {
            return Err(self.map_wire_error(err));
        }
        let cred = res
            .credential
            .ok_or_else(|| OAuthError::Protocol("process OAuth returned no credential".into()))?;
        if cred.oauth_type != self.info.oauth_type {
            return Err(OAuthError::Protocol(format!(
                "process OAuth returned unexpected oauth_type `{}` (expected `{}`)",
                cred.oauth_type, self.info.oauth_type
            )));
        }
        if cred.access_token.trim().is_empty() {
            return Err(OAuthError::Protocol(
                "process OAuth returned an empty access_token".into(),
            ));
        }
        Ok(OAuthCredential {
            oauth_type: cred.oauth_type,
            client_id: cred.client_id,
            access_token: cred.access_token,
            refresh_token: cred.refresh_token,
            expires_at: cred.expires_at,
            account_id: cred.account_id,
            id_token: cred.id_token,
        })
    }

    fn map_wire_error(&self, err: ProviderOAuthErrorWire) -> OAuthError {
        let msg = if err.message.trim().is_empty() {
            "OAuth request failed".to_owned()
        } else {
            err.message
        };
        match err.kind {
            ProviderOAuthErrorKindWire::NeedsLogin => {
                OAuthError::needs_login("", &self.info.oauth_type, msg)
            }
            ProviderOAuthErrorKindWire::Entitlement => OAuthError::Entitlement {
                provider: String::new(),
                detail: msg,
            },
            ProviderOAuthErrorKindWire::Network => OAuthError::Network(msg),
            ProviderOAuthErrorKindWire::Protocol => OAuthError::Protocol(msg),
            ProviderOAuthErrorKindWire::Timeout => OAuthError::Timeout(msg),
        }
    }

    fn validate_authorize_url(&self, raw: &str) -> Result<reqwest::Url, OAuthError> {
        let url = reqwest::Url::parse(raw)
            .map_err(|_| OAuthError::Protocol("invalid OAuth authorize URL".into()))?;
        let origin = url.origin().ascii_serialization();
        if url.scheme() != "https"
            || !self.info.authorize_origins.contains(&origin)
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(OAuthError::Protocol("unsafe OAuth authorize URL".into()));
        }
        Ok(url)
    }

    async fn run_login(&self, req: OAuthLoginRequest) -> Result<OAuthCredential, OAuthError> {
        let use_loopback = if req.loopback {
            true
        } else if self.info.supports_loopback && self.info.supports_manual_code {
            req.browser != Some(false)
        } else {
            self.info.supports_loopback
        };

        let loopback_path = self.info.loopback_path.as_deref().unwrap_or("/callback");
        let (listener, redirect_uri) = if use_loopback {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            (
                Some(listener),
                Some(format!("http://localhost:{port}{loopback_path}")),
            )
        } else {
            (None, None)
        };

        let start = self
            .conn
            .call_provider_oauth_start(
                ProviderOAuthStartParams {
                    oauth_type: self.info.oauth_type.clone(),
                    loopback: use_loopback,
                    redirect_uri,
                    client_id: req.client_id,
                    login_hint: req.login_hint,
                },
                OAUTH_RPC_TIMEOUT,
            )
            .await
            .map_err(Self::map_plugin_err)?;

        if start.flow_id.trim().is_empty() || start.state.trim().is_empty() {
            return Err(OAuthError::Protocol(
                "process OAuth start returned empty flow_id or state".into(),
            ));
        }
        let authorize_url = self.validate_authorize_url(&start.authorize_url)?;
        eprintln!("Open {authorize_url}");
        if req.browser.unwrap_or(start.loopback) {
            let cmd = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let s = authorize_url.as_str().to_owned();
            tokio::spawn(async move {
                let _ = tokio::process::Command::new(cmd)
                    .arg(s)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await;
            });
        }

        let (code, state) = if start.loopback {
            let l = listener
                .ok_or_else(|| OAuthError::Protocol("unexpected OAuth loopback callback".into()))?;
            accept_loopback_callback(l, loopback_path, &start.state).await?
        } else {
            let prompt = start
                .manual_code_prompt
                .as_deref()
                .unwrap_or("Paste authorization code: ");
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
            let raw = tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                Ok::<String, std::io::Error>(line)
            })
            .await
            .map_err(|e| {
                OAuthError::Protocol(format!("failed reading authorization code: {e}"))
            })??;
            parse_manual_oauth_code(&raw, &start.state)?
        };

        let exchanged = self
            .conn
            .call_provider_oauth_exchange(
                ProviderOAuthExchangeParams {
                    oauth_type: self.info.oauth_type.clone(),
                    flow_id: start.flow_id,
                    code,
                    state: Some(state),
                },
                OAUTH_RPC_TIMEOUT,
            )
            .await
            .map_err(Self::map_plugin_err)?;
        self.map_oauth_result(exchanged)
    }
}

async fn accept_loopback_callback(
    listener: TcpListener,
    expected_path: &str,
    expected_state: &str,
) -> Result<(String, String), OAuthError> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = Vec::new();
        let read = timeout(
            Duration::from_secs(5),
            BufReader::new(&mut stream)
                .take(8192)
                .read_until(b'\n', &mut bytes),
        )
        .await;
        let line = std::str::from_utf8(&bytes)
            .ok()
            .filter(|_| matches!(read, Ok(Ok(_))) && bytes.ends_with(b"\n"));
        let target = line
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.split_once(' '))
            .map(|(t, _)| t);
        let prefix = format!("{expected_path}?");
        let url = target
            .filter(|t| t.starts_with(&prefix))
            .and_then(|t| reqwest::Url::parse(&format!("http://localhost{t}")).ok());
        let mut params: BTreeMap<String, String> = url
            .as_ref()
            .map(|u| u.query_pairs().into_owned().collect())
            .unwrap_or_default();
        let state = params.remove("state");
        let valid_state = state.as_deref() == Some(expected_state);
        if valid_state && let Some(err) = params.remove("error") {
            let desc = params.remove("error_description");
            let body = "Authorization was denied. You can close this tab and return to Hya.";
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
            let detail = match desc {
                Some(d) if !d.is_empty() => format!("{err}: {d}"),
                _ => err,
            };
            return Err(OAuthError::Protocol(format!(
                "OAuth authorization failed: {detail}"
            )));
        }
        let code = if valid_state {
            params.remove("code").filter(|c| !c.is_empty())
        } else {
            None
        };
        let (status, body) = if code.is_some() {
            (
                "200 OK",
                "OAuth callback received. You can close this tab and return to Hya.",
            )
        } else {
            ("400 Bad Request", "Invalid OAuth callback.")
        };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
        if let Some(code) = code {
            return Ok((code, expected_state.to_owned()));
        }
    }
}

fn parse_manual_oauth_code(
    raw: &str,
    expected_state: &str,
) -> Result<(String, String), OAuthError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(OAuthError::Protocol(
            "authorization code must not be empty".into(),
        ));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let url = reqwest::Url::parse(trimmed)
            .map_err(|_| OAuthError::Protocol("invalid callback URL".into()))?;
        let mut params: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
        if let Some(err) = params.remove("error") {
            return Err(OAuthError::Protocol(format!(
                "OAuth authorization failed: {err}"
            )));
        }
        let code = params
            .remove("code")
            .filter(|c| !c.is_empty())
            .ok_or_else(|| OAuthError::Protocol("callback URL missing `code` parameter".into()))?;
        let state = params
            .remove("state")
            .unwrap_or_else(|| expected_state.to_owned());
        if state != expected_state {
            return Err(OAuthError::Protocol("OAuth state mismatch".into()));
        }
        return Ok((code, state));
    }
    if let Some((code, state)) = trimmed.split_once('#') {
        let code = code.trim();
        let state = state.trim();
        if code.is_empty() {
            return Err(OAuthError::Protocol(
                "authorization code must not be empty".into(),
            ));
        }
        if !state.is_empty() && state != expected_state {
            return Err(OAuthError::Protocol("OAuth state mismatch".into()));
        }
        return Ok((code.to_owned(), expected_state.to_owned()));
    }
    Ok((trimmed.to_owned(), expected_state.to_owned()))
}

impl ProviderAuthFlow for ProcessProviderAuthFlow {
    fn oauth_type(&self) -> &str {
        &self.info.oauth_type
    }

    fn default_base_url(&self) -> &str {
        &self.info.default_base_url
    }

    fn default_model(&self) -> &str {
        &self.info.default_model
    }

    fn supports_loopback(&self) -> bool {
        self.info.supports_loopback
    }

    fn supports_revoke(&self) -> bool {
        self.info.supports_revoke
    }

    fn revoke<'a>(
        &'a self,
        cred: &'a OAuthCredential,
        _http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<(), OAuthError>> {
        Box::pin(async move {
            if !self.info.supports_revoke || cred.oauth_type != self.info.oauth_type {
                return Err(OAuthError::Protocol(
                    "OAuth revocation is unsupported".into(),
                ));
            }
            let res = self
                .conn
                .call_provider_oauth_revoke(
                    ProviderOAuthRevokeParams {
                        oauth_type: self.info.oauth_type.clone(),
                        refresh_token: cred.refresh_token.clone(),
                        client_id: cred.client_id.clone(),
                    },
                    OAUTH_RPC_TIMEOUT,
                )
                .await
                .map_err(Self::map_plugin_err)?;
            if let Some(err) = res.error {
                return Err(self.map_wire_error(err));
            }
            if !res.ok {
                return Err(OAuthError::Protocol("OAuth revocation failed".into()));
            }
            Ok(())
        })
    }

    fn login<'a>(
        &'a self,
        request: OAuthLoginRequest,
        _http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>> {
        Box::pin(async move {
            timeout(request.timeout, self.run_login(request))
                .await
                .map_err(|_| OAuthError::Timeout("process OAuth login".into()))?
        })
    }

    fn refresh<'a>(
        &'a self,
        credential: &'a OAuthCredential,
        _http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>> {
        Box::pin(async move {
            if credential.oauth_type != self.info.oauth_type {
                return Err(OAuthError::Protocol(
                    "OAuth credential type does not match the flow".into(),
                ));
            }
            let res = self
                .conn
                .call_provider_oauth_refresh(
                    ProviderOAuthRefreshParams {
                        oauth_type: self.info.oauth_type.clone(),
                        refresh_token: credential.refresh_token.clone(),
                        client_id: credential.client_id.clone(),
                    },
                    OAUTH_RPC_TIMEOUT,
                )
                .await
                .map_err(Self::map_plugin_err)?;
            let mut refreshed = self.map_oauth_result(res)?;
            if refreshed.refresh_token.is_empty() {
                refreshed
                    .refresh_token
                    .clone_from(&credential.refresh_token);
            }
            if refreshed.account_id.is_none() {
                refreshed.account_id.clone_from(&credential.account_id);
            }
            if refreshed.client_id.is_none() {
                refreshed.client_id.clone_from(&credential.client_id);
            }
            if refreshed.id_token.is_none() {
                refreshed.id_token.clone_from(&credential.id_token);
            }
            Ok(refreshed)
        })
    }
}

fn classify_discovery_result(res: ProviderModelsResult) -> ProviderDiscoveryOutcome {
    if let Some(err) = res.error {
        let is_auth_http_status = err.kind == ProviderCatalogErrorKindWire::HttpStatus
            && matches!(err.status, Some(401 | 403));
        if !is_auth_http_status {
            return ProviderDiscoveryOutcome::Failed {
                error: map_catalog_error(err),
            };
        }
        return match res.auth {
            ProviderAuthWire::AuthRequired => ProviderDiscoveryOutcome::AuthRequired,
            ProviderAuthWire::AuthRejected => ProviderDiscoveryOutcome::AuthRejected,
            ProviderAuthWire::Credentialed | ProviderAuthWire::Unauthenticated => {
                ProviderDiscoveryOutcome::Failed {
                    error: map_catalog_error(err),
                }
            }
        };
    }
    match res.auth {
        ProviderAuthWire::AuthRequired => return ProviderDiscoveryOutcome::AuthRequired,
        ProviderAuthWire::AuthRejected => return ProviderDiscoveryOutcome::AuthRejected,
        ProviderAuthWire::Credentialed | ProviderAuthWire::Unauthenticated => {}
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
    account_resolver: Option<AccountResolver>,
    account_refresher: Option<AccountRefresher>,
    account_lister: Option<AccountLister>,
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
            account_resolver: None,
            account_refresher: None,
            account_lister: None,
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
            with_account_resolver -> account_resolver: AccountResolver;
            with_account_refresher -> account_refresher: AccountRefresher;
            with_account_lister -> account_lister: AccountLister;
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

    fn effective_base_url<'a>(&'a self, resolved: &'a ResolvedAccount) -> &'a str {
        resolved
            .base_url_override
            .as_deref()
            .unwrap_or(&self.base_url)
    }

    async fn resolve_account(
        &self,
        selector: Option<&str>,
    ) -> Result<ResolvedAccount, ProviderError> {
        if let Some(resolver) = &self.account_resolver {
            return resolver(selector.map(str::to_owned)).await;
        }
        let (credential, session_headers) = if let Some(resolver) = &self.credential_resolver {
            resolver().await?
        } else {
            (self.credential.clone(), false)
        };
        Ok(ResolvedAccount {
            account_key: selector.unwrap_or("default").to_owned(),
            credential,
            session_headers,
            base_url_override: None,
            extra_headers: BTreeMap::new(),
        })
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

        // Pin resolved account, effective base_url, and bound headers ONCE for this attempt.
        let pinned = self
            .resolve_account(req.account_selector.as_deref())
            .await?;
        let pinned_base_url = self.effective_base_url(&pinned).to_owned();
        let mut current = pinned.clone();

        let max_attempts = self.retry.max_attempts.max(1);
        let max_transient = if req.skip_transient_retry {
            1
        } else {
            max_attempts
        };
        let started = Instant::now();
        let mut auth_recovered = false;
        let mut attempt = 0usize;

        loop {
            let mut merged_headers = current.extra_headers.clone();
            merged_headers.extend(headers.iter().map(|(k, v)| (k.clone(), v.clone())));
            let has_explicit_auth = merged_headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("authorization"));
            let attempted = (!has_explicit_auth)
                .then(|| current.credential.as_ref().map(|c| c.token.clone()))
                .flatten();
            let wire_cred = current
                .credential
                .as_ref()
                .filter(|c| !c.token().is_empty())
                .map(|c| ProviderCredentialWire {
                    token: c.token().to_owned(),
                    account_id: c.account_id.clone(),
                    oauth_type: c.oauth_type.clone(),
                });
            let params = ProviderStreamStartParams {
                stream_id: Uuid::new_v4().to_string(),
                kind: self.route_kind.clone(),
                provider_id: self.id.clone(),
                base_url: pinned_base_url.clone(),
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
                headers: merged_headers,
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

            let can_refresh = if self.account_resolver.is_some() {
                self.account_refresher.is_some() && pinned.account_key != "default"
            } else {
                self.account_refresher.is_some() || self.auth_refresher.is_some()
            };
            if !auth_recovered
                && matches!(
                    error,
                    ProviderError::HttpStatus {
                        status: 401 | 403,
                        ..
                    }
                )
                && (attempt + 1 < max_attempts || req.skip_transient_retry)
                && can_refresh
                && let Some(stale) = attempted
            {
                let pinned_sel = self
                    .account_resolver
                    .is_some()
                    .then_some(pinned.account_key.as_str());
                let refresh_res = if let Some(refresher) = &self.account_refresher {
                    refresher(pinned_sel.map(str::to_owned), stale.clone()).await
                } else if let Some(refresher) = &self.auth_refresher {
                    refresher(stale.clone()).await
                } else {
                    Ok(())
                };
                match refresh_res {
                    Ok(()) => {
                        let refreshed = self.resolve_account(pinned_sel).await?;
                        if refreshed.account_key != pinned.account_key
                            || self.effective_base_url(&refreshed) != pinned_base_url
                            || refreshed.extra_headers != pinned.extra_headers
                            || refreshed.session_headers != pinned.session_headers
                        {
                            return Err(ProviderError::Http(
                                "pinned account binding changed during auth refresh".into(),
                            ));
                        }
                        if refreshed.credential.as_ref().map(RouteCredential::token)
                            != Some(stale.expose_secret().as_str())
                        {
                            current = refreshed;
                            auth_recovered = true;
                            continue;
                        }
                    }
                    Err(e @ ProviderError::AuthExpired { .. }) => return Err(e),
                    Err(_) => {}
                }
            }

            if attempt + 1 >= max_transient || !error.is_retryable_before_stream() {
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
            attempt += 1;
        }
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

    fn account_candidates(&self) -> Vec<ProviderAccountCandidate> {
        self.account_lister
            .as_ref()
            .map_or_else(Vec::new, |lister| lister())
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
            account_selector: None,
            skip_transient_retry: false,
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

    #[tokio::test]
    async fn process_provider_multi_account_pre_stream_429_failover_and_bound_endpoints() {
        use crate::engine::{AgentSpec, EventBus, RuntimeRegistry, SessionEngine};
        use crate::provider::http::{ResolvedAccount, RetryConfig};
        use crate::provider::{
            ProcessProvider, Provider as _, ProviderAccountCandidate, ProviderError, ProviderRouter,
        };
        use crate::store::SessionStore;
        use crate::tool::host_runtime::{
            HookPoint, HostError, NativeHook, NativeProviderAccountSelectInput,
            NativeProviderAccountSelectOutcome, NativeProviderAttemptObservation,
        };
        use crate::tool::{PermissionPlane, PermissionPolicy};
        use futures::future::BoxFuture;
        use hya_native_v3_wire::domain::{AgentName, FinishReason, ModelRef, SessionKind};
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use tokio_util::sync::CancellationToken;

        const POOL_MOCK_PY: &str = r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocol_version": 1,
            "plugin": {"id": "mock-pool-prov", "version": "0.1.0", "kind": "bun"},
            "tools": [],
            "hooks": [],
            "providers": [{
                "kind": "mock-pool-anthropic",
                "aliases": [],
                "description": "Mock Anthropic pool provider",
                "prompt_cache": True,
                "tool_images": True,
                "min_output_tokens": 1,
                "reasoning_replay": "signed_current_turn",
                "reasoning_variant_labels": ["low", "high"],
                "supports_subscription_auth": False
            }]
        }})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        break
    elif method == "provider/stream_start":
        sid = params["stream_id"]
        sess = params["session"]
        msg_id = params["message"]
        token = (params.get("credential") or {}).get("token", "")
        base_url = params.get("base_url", "")
        hdr = (params.get("headers") or {}).get("X-Relay-Slot", "")
        send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        if token == "sk-acct-1":
            send({"jsonrpc": "2.0", "method": "provider/stream_end", "params": {
                "stream_id": sid,
                "error": {
                    "kind": "http_status",
                    "status": 429,
                    "message": "rate limited sk-acct-1-raw-secret",
                    "retry_after_ms": 30000
                }
            }})
        else:
            t_part = "00000000-0000-4000-8000-000000000010"
            reply = f"OK:{token}@{base_url}|{hdr}"
            send({"jsonrpc": "2.0", "method": "provider/stream_event", "params": {"stream_id": sid, "events": [
                {"type": "text_start", "session": sess, "message": msg_id, "part": t_part},
                {"type": "text_delta", "session": sess, "message": msg_id, "part": t_part, "delta": reply},
                {"type": "text_end", "session": sess, "message": msg_id, "part": t_part},
                {"type": "message_finished", "session": sess, "message": msg_id, "role": "assistant", "finish": "stop", "tokens": {"input": 12, "output": 4}}
            ]}})
            send({"jsonrpc": "2.0", "method": "provider/stream_end", "params": {"stream_id": sid, "error": None}})
"#;

        let prepared = prepare_package(BundleSource::new(
            "mock-pool-prov",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    r#"kind: Bundle
schema_version: 2
identity:
  id: test/provider-pool
  version: 0.1.0
  publisher: test
namespace: mock-pool-prov
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/dist/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.py }
"#
                    .as_bytes(),
                ),
                SourceFile::new("dist/main.py", POOL_MOCK_PY.as_bytes()),
            ],
        ))
        .unwrap();
        let active = ActiveBundles {
            installed: vec![prepared],
            disabled: Default::default(),
            unreadable: Vec::new(),
            preloaded: None,
        };
        let kinds = load_from_active(&active).await.unwrap();
        let pk = kinds.process_provider("mock-pool-anthropic").unwrap();

        let candidates = vec![
            ProviderAccountCandidate {
                account_id: "1".into(),
                label: Some("acct-1".into()),
                auth_kind: "api_key".into(),
                email: None,
                base_url_host: Some("https://relay-a.example.com".into()),
                active: true,
                signed_in: true,
                expired: false,
            },
            ProviderAccountCandidate {
                account_id: "2".into(),
                label: Some("acct-2".into()),
                auth_kind: "api_key".into(),
                email: None,
                base_url_host: Some("https://relay-b.example.com".into()),
                active: false,
                signed_in: true,
                expired: false,
            },
        ];
        let cand_lister = candidates.clone();
        let resolved_selectors = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let sel_log = resolved_selectors.clone();
        let proc_provider = ProcessProvider::new(
            "anthropic",
            Arc::clone(pk),
            Some("mock-pool-anthropic"),
            "https://default.example.com/v1",
            None,
            ["claude-sonnet".to_owned()],
        )
        .with_retry(RetryConfig {
            max_attempts: 3,
            backoff_base: Duration::from_millis(5),
            backoff_max: Duration::from_millis(20),
        })
        .with_account_lister(Arc::new(move || cand_lister.clone()))
        .with_account_resolver(Arc::new(move |sel| {
            let sel_log = sel_log.clone();
            Box::pin(async move {
                sel_log.lock().unwrap().push(sel.clone());
                match sel.as_deref().unwrap_or("1") {
                    "1" => Ok(ResolvedAccount {
                        account_key: "1".into(),
                        credential: Some(RouteCredential::new("sk-acct-1", None)),
                        session_headers: false,
                        base_url_override: Some("https://relay-a.example.com/v1".into()),
                        extra_headers: BTreeMap::from([("X-Relay-Slot".into(), "slot-a".into())]),
                    }),
                    "2" => Ok(ResolvedAccount {
                        account_key: "2".into(),
                        credential: Some(RouteCredential::new("sk-acct-2", None)),
                        session_headers: false,
                        base_url_override: Some("https://relay-b.example.com/v1".into()),
                        extra_headers: BTreeMap::from([("X-Relay-Slot".into(), "slot-b".into())]),
                    }),
                    other => Err(ProviderError::Http(format!("unknown {other}"))),
                }
            })
        }));

        // Verify ProcessProvider exposes its account candidates directly.
        assert_eq!(proc_provider.account_candidates().len(), 2);

        struct PoolHook {
            script: Mutex<VecDeque<NativeProviderAccountSelectOutcome>>,
            selects: Arc<Mutex<Vec<NativeProviderAccountSelectInput>>>,
            attempts: Arc<Mutex<Vec<NativeProviderAttemptObservation>>>,
        }
        impl NativeHook for PoolHook {
            fn id(&self) -> &str {
                "proc-pool-hook"
            }
            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::ProviderSelectAccount, HookPoint::ProviderAttempt]
            }
            fn provider_select_account(
                &self,
                input: NativeProviderAccountSelectInput,
            ) -> BoxFuture<'_, Result<Option<NativeProviderAccountSelectOutcome>, HostError>>
            {
                self.selects.lock().unwrap().push(input);
                let next = self.script.lock().unwrap().pop_front();
                Box::pin(async move { Ok(next) })
            }
            fn provider_attempt(
                &self,
                obs: NativeProviderAttemptObservation,
            ) -> BoxFuture<'_, Result<(), HostError>> {
                self.attempts.lock().unwrap().push(obs);
                Box::pin(async { Ok(()) })
            }
        }

        let selects = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let hook = Arc::new(PoolHook {
            script: Mutex::new(VecDeque::from([
                NativeProviderAccountSelectOutcome {
                    select_account: Some("1".into()),
                    skip_same_account_retry: true,
                    pool_exhausted: false,
                },
                NativeProviderAccountSelectOutcome {
                    select_account: Some("2".into()),
                    skip_same_account_retry: true,
                    pool_exhausted: false,
                },
            ])),
            selects: selects.clone(),
            attempts: attempts.clone(),
        });

        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().into_owned();
        let store = SessionStore::connect_memory().await.unwrap();
        let project = store
            .create_project("proc-pool", std::slice::from_ref(&dir_str))
            .await
            .unwrap();
        let router = Arc::new(ProviderRouter::new().with(Arc::new(proc_provider)));
        let runtime = Arc::new(RuntimeRegistry::new(
            crate::core_kernel::kernel::tools::standard_registry(),
            Arc::new(crate::engine::AgentCatalog::new(Arc::default()).unwrap()),
        ));
        let engine = Arc::new(
            SessionEngine::new(
                store,
                router,
                runtime,
                PermissionPlane::new(PermissionPolicy::default()).0,
                EventBus::default(),
            )
            .with_hooks(hook),
        );
        let session = engine
            .create(crate::engine::CreateSession {
                parent: None,
                project: Some(project.id),
                kind: SessionKind::default(),
                agent: AgentName::new("build"),
                model: ModelRef::new("anthropic/claude-sonnet"),
                workdir: dir_str,
            })
            .await
            .unwrap();
        engine
            .admit_user_prompt(session, "hello".into())
            .await
            .unwrap();
        let agent = AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("anthropic/claude-sonnet"),
            workdir: dir.path().to_path_buf(),
            system_prompt: String::new(),
            reasoning: None,
        };
        assert_eq!(
            engine
                .run_turn(session, &agent, CancellationToken::new())
                .await
                .unwrap(),
            FinishReason::Stop
        );

        // Account 1 failed with 429 once (skip_same_account_retry honored -> no 3x backoff!),
        // then account 2 succeeded using its own bound base_url and X-Relay-Slot header!
        assert_eq!(
            *resolved_selectors.lock().unwrap(),
            vec![Some("1".into()), Some("2".into())]
        );
        let proj = engine.read_projection(session).await.unwrap();
        let text: String = proj
            .session
            .messages
            .iter()
            .filter(|m| m.role == hya_native_v3_wire::domain::Role::Assistant)
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                hya_native_v3_wire::domain::PartProjection::Text { text, .. } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(text, "OK:sk-acct-2@https://relay-b.example.com/v1|slot-b");

        let sels = selects.lock().unwrap();
        let obs = attempts.lock().unwrap();
        assert_eq!(sels.len(), 2);
        assert_eq!(obs.len(), 2);
        let last_err = sels[1].last_error.as_ref().unwrap();
        assert_eq!(last_err.http_status, Some(429));
        assert_eq!(last_err.retry_after_secs, Some(30));
        assert!(!last_err.message.contains("sk-acct-1-raw-secret"));
        assert_eq!(obs[0].account_id, "1");
        assert_eq!(obs[0].outcome, "error");
        assert_eq!(obs[0].attempt_id, last_err.attempt_id);
        assert_eq!(obs[1].account_id, "2");
        assert_eq!(obs[1].outcome, "ok");
        assert_ne!(obs[0].attempt_id, obs[1].attempt_id);
    }

    #[tokio::test]
    async fn process_provider_discover_prefers_transport_error_over_auth_required() {
        use crate::provider::CatalogFailure;

        const ERROR_MOCK_PY: &str = r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocol_version": 1,
            "plugin": {"id": "mock-err-prov", "version": "0.1.0", "kind": "bun"},
            "tools": [],
            "hooks": [],
            "providers": [{
                "kind": "mock-err-proc",
                "aliases": [],
                "description": "Mock error classification provider",
                "prompt_cache": False,
                "tool_images": False,
                "min_output_tokens": 1,
                "reasoning_replay": "none",
                "reasoning_variant_labels": [],
                "supports_subscription_auth": True
            }]
        }})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        break
    elif method == "provider/models":
        mode = (params.get("headers") or {}).get("x-test-mode", "")
        if mode == "auth_required_transport":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "transport", "message": "claude executable not found"}
            }})
        elif mode == "auth_required_timeout":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "timeout", "message": "sdk timed out"}
            }})
        elif mode == "auth_required_invalid_url":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "invalid_url", "message": "bad url"}
            }})
        elif mode == "auth_required_decode":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "decode", "message": "invalid json"}
            }})
        elif mode == "auth_required_schema":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "schema", "message": "unexpected schema"}
            }})
        elif mode == "auth_required_http_500":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "http_status", "status": 500, "message": "server error"}
            }})
        elif mode == "auth_required_http_401":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "http_status", "status": 401, "message": "unauthorized"}
            }})
        elif mode == "auth_rejected_http_403":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_rejected",
                "models": [],
                "error": {"kind": "http_status", "status": 403, "message": "forbidden"}
            }})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": []
            }})
"#;

        let prepared = prepare_package(BundleSource::new(
            "mock-err-prov",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    r#"kind: Bundle
schema_version: 2
identity:
  id: test/provider-err
  version: 0.1.0
  publisher: test
namespace: mock-err-prov
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/dist/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.py }
"#
                    .as_bytes(),
                ),
                SourceFile::new("dist/main.py", ERROR_MOCK_PY.as_bytes()),
            ],
        ))
        .unwrap();
        let active = ActiveBundles {
            installed: vec![prepared],
            disabled: Default::default(),
            unreadable: Vec::new(),
            preloaded: None,
        };
        let kinds = load_from_active(&active).await.unwrap();
        let pk = kinds.process_provider("mock-err-proc").unwrap();

        let run = |mode: &str| {
            let hdrs = BTreeMap::from([("x-test-mode".into(), mode.into())]);
            async move {
                pk.discover(
                    "anthropic",
                    Some("mock-err-proc"),
                    "https://api.anthropic.com/v1",
                    Some(RouteCredential::new("sk-ant-test", None)),
                    &hdrs,
                )
                .await
            }
        };

        assert!(matches!(
            run("auth_required_transport").await,
            ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::Transport
            }
        ));
        assert!(matches!(
            run("auth_required_timeout").await,
            ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::Timeout
            }
        ));
        assert!(matches!(
            run("auth_required_invalid_url").await,
            ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::InvalidUrl
            }
        ));
        assert!(matches!(
            run("auth_required_decode").await,
            ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::Decode
            }
        ));
        assert!(matches!(
            run("auth_required_schema").await,
            ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::Schema
            }
        ));
        assert!(matches!(
            run("auth_required_http_500").await,
            ProviderDiscoveryOutcome::Failed {
                error: CatalogFailure::HttpStatus { status: 500 }
            }
        ));
        assert!(matches!(
            run("auth_required_http_401").await,
            ProviderDiscoveryOutcome::AuthRequired
        ));
        assert!(matches!(
            run("auth_rejected_http_403").await,
            ProviderDiscoveryOutcome::AuthRejected
        ));
        assert!(matches!(
            run("auth_required_only").await,
            ProviderDiscoveryOutcome::AuthRequired
        ));
    }

    #[test]
    fn parse_manual_oauth_code_handles_raw_hash_and_url() {
        use super::parse_manual_oauth_code;

        assert_eq!(
            parse_manual_oauth_code("abc123", "st-1").unwrap(),
            ("abc123".into(), "st-1".into())
        );
        assert_eq!(
            parse_manual_oauth_code("abc123#st-1\n", "st-1").unwrap(),
            ("abc123".into(), "st-1".into())
        );
        assert_eq!(
            parse_manual_oauth_code(
                "http://localhost:53692/callback?code=urlcode&state=st-1",
                "st-1"
            )
            .unwrap(),
            ("urlcode".into(), "st-1".into())
        );
        assert!(parse_manual_oauth_code("abc123#wrong", "st-1").is_err());
        assert!(
            parse_manual_oauth_code(
                "http://localhost:53692/callback?error=access_denied&state=st-1",
                "st-1"
            )
            .is_err()
        );
        assert!(parse_manual_oauth_code("   ", "st-1").is_err());
    }

    #[tokio::test]
    async fn process_provider_oauth_registration_loopback_login_refresh_and_credential_forwarding()
    {
        use std::sync::Arc;

        use crate::app::installed_bundle_refresh::ActiveBundles;
        use crate::app::provider_kinds::load_from_active;
        use crate::provider::{OAuthError, OAuthHttpClient, OAuthLoginRequest};

        let tmp = tempfile::tempdir().unwrap();
        let redirect_file = tmp.path().join("redirect.txt");
        let server_py = format!(
            r#"import json, sys
REDIRECT_FILE = {redirect_file:?}

def reply(rid, result=None, error=None):
    frame = {{"jsonrpc": "2.0", "id": rid}}
    if error is not None:
        frame["error"] = error
    else:
        frame["result"] = result
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if method == "initialize":
        reply(rid, {{
            "protocol_version": 1,
            "plugin": {{"id": "mock-oauth-prov", "version": "0.1.0", "kind": "bun"}},
            "hooks": [],
            "tools": [],
            "providers": [{{
                "kind": "mock-oauth-anthropic",
                "aliases": [],
                "description": "Mock OAuth process provider",
                "min_output_tokens": 1,
                "prompt_cache": True,
                "tool_images": True,
                "reasoning_replay": "none",
                "reasoning_variant_labels": [],
                "supports_subscription_auth": True,
                "oauth": {{
                    "oauth_type": "mock-claude-plan",
                    "default_base_url": "https://api.anthropic.com/v1",
                    "default_model": "claude-sonnet-4-6",
                    "supports_loopback": True,
                    "supports_manual_code": True,
                    "supports_revoke": False,
                    "loopback_path": "/callback",
                    "authorize_origins": ["https://claude.ai"]
                }}
            }}]
        }})
    elif method == "provider/oauth_start":
        assert params["oauth_type"] == "mock-claude-plan"
        assert params["loopback"] is True
        redirect_uri = params["redirect_uri"]
        with open(REDIRECT_FILE, "w") as f:
            f.write(redirect_uri + "\nstate-xyz\n")
        reply(rid, {{
            "flow_id": "flow-1",
            "authorize_url": "https://claude.ai/oauth/authorize?state=state-xyz",
            "state": "state-xyz",
            "loopback": True
        }})
    elif method == "provider/oauth_exchange":
        assert params["flow_id"] == "flow-1"
        assert params["code"] == "cb-code-99"
        assert params["state"] == "state-xyz"
        reply(rid, {{
            "credential": {{
                "oauth_type": "mock-claude-plan",
                "client_id": "cid-1",
                "access_token": "sk-ant-oat01-initial",
                "refresh_token": "sk-ant-ort01-initial",
                "expires_at": "2099-01-01T00:00:00Z",
                "account_id": "acct-42"
            }}
        }})
    elif method == "provider/oauth_refresh":
        if params["refresh_token"] == "sk-ant-ort01-revoked":
            reply(rid, {{
                "error": {{"kind": "needs_login", "message": "invalid_grant"}}
            }})
        else:
            assert params["refresh_token"] == "sk-ant-ort01-initial"
            reply(rid, {{
                "credential": {{
                    "oauth_type": "mock-claude-plan",
                    "client_id": "cid-1",
                    "access_token": "sk-ant-oat01-refreshed",
                    "refresh_token": "sk-ant-ort01-rotated",
                    "expires_at": "2099-01-02T00:00:00Z"
                }}
            }})
    elif method == "provider/models":
        cred = params.get("credential") or {{}}
        assert cred.get("token") == "sk-ant-oat01-refreshed"
        assert cred.get("oauth_type") == "mock-claude-plan"
        reply(rid, {{
            "auth": "credentialed",
            "models": [{{"id": "claude-sonnet-4-6"}}],
            "error": None
        }})
    elif method == "shutdown":
        reply(rid, {{}})
        break
"#,
            redirect_file = redirect_file.display().to_string(),
        );

        let prepared = prepare_package(BundleSource::new(
            "mock-oauth-prov",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    r#"kind: Bundle
schema_version: 2
identity:
  id: test/mock-oauth-anthropic
  version: 0.1.0
  publisher: test
namespace: mock-oauth-prov
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/dist/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.py }
"#
                    .as_bytes(),
                ),
                SourceFile::new("dist/main.py", server_py.as_bytes()),
            ],
        ))
        .unwrap();
        let active = ActiveBundles {
            installed: vec![prepared],
            disabled: Default::default(),
            unreadable: Vec::new(),
            preloaded: None,
        };
        let kinds = load_from_active(&active).await.unwrap();
        assert!(kinds.supports_oauth("mock-oauth-anthropic"));
        let oauth_kind = kinds.oauth_kind("mock-claude-plan").unwrap();
        assert_eq!(oauth_kind.flow.oauth_type(), "mock-claude-plan");
        assert!(oauth_kind.flow.supports_loopback());
        assert!(!oauth_kind.flow.supports_revoke());

        let redirect_file_bg = redirect_file.clone();
        let callback_task = tokio::spawn(async move {
            for _ in 0..100 {
                if let Ok(content) = std::fs::read_to_string(&redirect_file_bg) {
                    let mut lines = content.lines();
                    if let (Some(uri), Some(state)) = (lines.next(), lines.next()) {
                        let url = format!("{uri}?code=cb-code-99&state={state}");
                        let resp = reqwest::get(&url).await.unwrap();
                        assert_eq!(resp.status(), 200);
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("timed out waiting for loopback redirect URI");
        });

        let http = Arc::new(crate::provider::ReqwestOAuthHttpClient::new().unwrap());
        let cred = oauth_kind
            .flow
            .login(
                OAuthLoginRequest {
                    client_id: None,
                    login_hint: None,
                    id_token_hint: None,
                    loopback: true,
                    browser: Some(false),
                    timeout: Duration::from_secs(15),
                },
                Arc::clone(&http) as Arc<dyn OAuthHttpClient>,
            )
            .await
            .unwrap();
        callback_task.await.unwrap();
        assert_eq!(cred.access_token, "sk-ant-oat01-initial");
        assert_eq!(cred.refresh_token, "sk-ant-ort01-initial");
        assert_eq!(cred.account_id.as_deref(), Some("acct-42"));

        let refreshed = oauth_kind
            .flow
            .refresh(&cred, Arc::clone(&http) as Arc<dyn OAuthHttpClient>)
            .await
            .unwrap();
        assert_eq!(refreshed.access_token, "sk-ant-oat01-refreshed");
        assert_eq!(refreshed.refresh_token, "sk-ant-ort01-rotated");
        // Preserves account_id when omitted in refresh reply.
        assert_eq!(refreshed.account_id.as_deref(), Some("acct-42"));

        let pk = kinds.process_provider("mock-oauth-anthropic").unwrap();
        let disc = pk
            .discover(
                "anthropic",
                Some("mock-oauth-anthropic"),
                "https://api.anthropic.com/v1",
                Some(
                    RouteCredential::new(refreshed.access_token.clone(), refreshed.account_id)
                        .with_oauth_type(Some("mock-claude-plan".into())),
                ),
                &BTreeMap::new(),
            )
            .await;
        assert!(matches!(disc, ProviderDiscoveryOutcome::Discovered { .. }));

        let mut revoked = cred.clone();
        revoked.refresh_token = "sk-ant-ort01-revoked".into();
        let err = oauth_kind
            .flow
            .refresh(&revoked, http as Arc<dyn OAuthHttpClient>)
            .await
            .unwrap_err();
        assert!(matches!(err, OAuthError::NeedsLogin { .. }));
    }
}
