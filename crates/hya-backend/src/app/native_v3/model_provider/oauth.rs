use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, Write as _},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::provider::{
    OAuthCredential, OAuthError, OAuthHttpClient, OAuthLoginRequest, oauth::ProviderAuthFlow,
};
use crate::tool_loader::{Attachment, HOST_MESSAGE_BYTES, HostRpc, Incoming, Reply};
use futures::future::BoxFuture;
use hya_native_v3_wire::{
    dispatch::provider::{oauth, oauth_host},
    ffi::*,
    rpc::{CallError, Packet},
    wire::provider as p,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

use super::super::{LazyLoaded, Peer, attach_json, decode_json, scope_token};
use crate::app::oauth::decode_jwt_payload;

#[derive(Default)]
pub(in crate::app::native_v3) struct Flows(Mutex<HashMap<u64, Arc<Operation>>>);

impl Flows {
    pub(in crate::app::native_v3) fn offer(self: &Arc<Self>) -> HostRpc {
        let flows = self.clone();
        HostRpc {
            interfaces: vec![(
                "hya.native.v3.provider.OAuthHost",
                oauth_host::ID,
                oauth_host::REVISION,
            )],
            dispatch: Some(Arc::new(move |call, packet| {
                let operation = flows
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&call.options.context_token)
                    .cloned();
                Box::pin(async move {
                    let options = call.options;
                    let Some(operation) = operation else {
                        return Reply::new(STATUS_PERMISSION_DENIED, Vec::new());
                    };
                    if options.interface_id != oauth_host::ID {
                        return Reply::new(STATUS_UNIMPLEMENTED, Vec::new());
                    }
                    if packet.message.len() > HOST_MESSAGE_BYTES {
                        return Reply::new(STATUS_RESOURCE_EXHAUSTED, Vec::new());
                    }
                    tokio::select! {
                        () = call.cancelled() => Reply::new(STATUS_CANCELLED, Vec::new()),
                        reply = oauth_host::dispatch(operation.as_ref(), &call, oauth_host::REVISION,
                            options.method_id, options.encoding, packet) => Reply::from(reply),
                    }
                })
            })),
        }
    }
}

struct Operation {
    http: Arc<dyn OAuthHttpClient>,
    origins: Arc<HashSet<String>>,
    oauth_type: String,
    revoking: bool,
    data: Mutex<OperationData>,
}

#[derive(Default)]
struct OperationData {
    flow: Option<u64>,
    tokens: HashMap<u64, SecretString>,
    credential: Option<(u64, OAuthCredential)>,
}

impl OperationData {
    fn token(&self, token: u64) -> Result<String, CallError> {
        self.tokens
            .get(&token)
            .map(|secret| secret.expose_secret().clone())
            .ok_or_else(|| STATUS_PERMISSION_DENIED.into())
    }

    fn insert(&mut self, secret: String) -> u64 {
        let token = scope_token();
        self.tokens.insert(token, SecretString::new(secret));
        token
    }

    fn check_flow(&self, handle: u64) -> Result<(), CallError> {
        if self.flow.is_some_and(|flow| flow != handle) {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        Ok(())
    }
}

impl oauth_host::Handler<Incoming, Attachment> for Operation {
    async fn post(
        &self,
        _: &Incoming,
        input: Packet<p::PostRequest, Attachment>,
    ) -> Result<Packet<p::PostResponse, Attachment>, CallError> {
        let request = &input.message;
        let url = reqwest::Url::parse(&request.url).map_err(|_| STATUS_INVALID_ARGUMENT)?;
        if !self.origins.contains(&url.origin().ascii_serialization())
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        let form = {
            let data = self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            data.check_flow(request.flow)?;
            if data.credential.is_some() {
                return Err(STATUS_FAILED_PRECONDITION.into());
            }
            request
                .form
                .iter()
                .map(|field| {
                    let value = match &field.value {
                        Some(p::form_field::Value::Text(text)) => text.clone(),
                        Some(p::form_field::Value::SecretToken(token)) => data.token(*token)?,
                        None => return Err(STATUS_INVALID_ARGUMENT.into()),
                    };
                    Ok((field.name.clone(), value))
                })
                .collect::<Result<Vec<_>, CallError>>()?
        };
        let response = if let Some(reference) = &request.json {
            if !form.is_empty() {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            let json = decode_json(&input, Some(reference))
                .map_err(|_| STATUS_INVALID_ARGUMENT)?
                .ok_or(STATUS_INVALID_ARGUMENT)?;
            self.http.post_json(url.as_str(), &json).await
        } else {
            self.http.post_form(url.as_str(), &form).await
        }
        .map_err(|_| STATUS_UNAVAILABLE)?;
        if self.revoking {
            // Revocation replies carry only a status, including an empty 200.
            return Ok(Packet::new(p::PostResponse {
                status: u32::from(response.status),
                ..Default::default()
            }));
        }
        let mut body: Value = serde_json::from_str(&response.body).map_err(|_| STATUS_DATA_LOSS)?;
        let fields = ["access_token", "refresh_token", "id_token"]
            .into_iter()
            .chain(request.secret_response_fields.iter().map(String::as_str));
        let mut packet = Packet::new(p::PostResponse {
            status: u32::from(response.status),
            ..Default::default()
        });
        if let Some(object) = body.as_object_mut() {
            let mut extracted_account_id: Option<String> = None;
            let mut extracted_exp_secs: Option<i64> = None;
            for token_field in ["id_token", "access_token"] {
                if let Some(token) = object.get(token_field).and_then(Value::as_str)
                    && let Some(claims) = decode_jwt_payload(token)
                {
                    if extracted_account_id.is_none() {
                        extracted_account_id = extract_jwt_account_id(&claims);
                    }
                    if extracted_exp_secs.is_none() {
                        extracted_exp_secs = extract_jwt_exp_secs(&claims);
                    }
                    if token_field == "id_token" && claims.is_object() {
                        object.insert("id_token_claims".into(), claims);
                    }
                }
            }
            let mut data = self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for field in fields {
                if let Some(value) = object.remove(field) {
                    let token = value.as_str().ok_or(STATUS_DATA_LOSS)?;
                    if !token.is_empty() {
                        packet
                            .message
                            .secret_tokens
                            .insert(field.into(), data.insert(token.into()));
                    }
                }
            }
            if !object
                .get("account_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && let Some(account_id) = extracted_account_id
            {
                object.insert("account_id".into(), Value::String(account_id));
            }
            let has_valid_expires_in = object
                .get("expires_in")
                .and_then(Value::as_i64)
                .is_some_and(|secs| secs > 0);
            if !has_valid_expires_in && let Some(exp) = extracted_exp_secs {
                let now = time::OffsetDateTime::now_utc().unix_timestamp();
                let remaining = exp.saturating_sub(now);
                if remaining > 0 {
                    object.insert("expires_in".into(), Value::from(remaining));
                }
            }
        }
        packet.message.public_body =
            attach_json(&mut packet, &body).map_err(|_| STATUS_INTERNAL)?;
        Ok(packet)
    }

    async fn save_credential(
        &self,
        _: &Incoming,
        input: Packet<p::SaveCredentialRequest, Attachment>,
    ) -> Result<Packet<p::OAuthCredentialReceipt, Attachment>, CallError> {
        if self.revoking {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        let request = input.message;
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        data.check_flow(request.flow)?;
        if data.credential.is_some() {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        let credential_handle = scope_token();
        let access_token = data.token(request.access_token)?;
        let id_token = request
            .id_token
            .map(|token| data.token(token))
            .transpose()?;
        let expires_at = request
            .expires_at_millis
            .or_else(|| {
                jwt_exp_millis(id_token.as_deref()).or_else(|| jwt_exp_millis(Some(&access_token)))
            })
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        let account_id = request.account_id.filter(|id| !id.is_empty()).or_else(|| {
            jwt_account_id(id_token.as_deref()).or_else(|| jwt_account_id(Some(&access_token)))
        });
        let formatted =
            time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(expires_at) * 1_000_000)
                .map_err(|_| STATUS_INVALID_ARGUMENT)?
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        let credential = OAuthCredential {
            oauth_type: self.oauth_type.clone(),
            client_id: request.client_id.filter(|id| !id.is_empty()),
            access_token,
            refresh_token: request
                .refresh_token
                .map(|token| data.token(token))
                .transpose()?
                .unwrap_or_default(),
            id_token,
            expires_at: formatted,
            account_id: account_id.clone(),
        };
        data.credential = Some((credential_handle, credential));
        Ok(Packet::new(p::OAuthCredentialReceipt {
            credential_handle,
            expires_at_millis: Some(expires_at),
            account_id,
        }))
    }
}

pub(super) struct Flow {
    _generation: Arc<LazyLoaded>,
    peer: Peer,
    handle: u64,
    revision: u32,
    facts: p::OAuthRegistration,
    origins: Arc<HashSet<String>>,
    flows: Arc<Flows>,
}

impl Flow {
    pub(super) fn register(
        generation: Arc<LazyLoaded>,
        handle: u64,
        facts: p::OAuthRegistration,
        flows: Arc<Flows>,
    ) -> anyhow::Result<Arc<dyn ProviderAuthFlow>> {
        anyhow::ensure!(
            !facts.oauth_type.is_empty() && !facts.http_origins.is_empty(),
            "native OAuth registration requires a type and HTTP origins"
        );
        anyhow::ensure!(
            !facts.loopback_only || facts.supports_loopback,
            "native OAuth loopback_only requires supports_loopback"
        );
        let origins = facts
            .http_origins
            .iter()
            .map(|value| {
                let url = reqwest::Url::parse(value)?;
                anyhow::ensure!(
                    url.path() == "/"
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && (url.scheme() == "https"
                            || (url.scheme() == "http"
                                && url.host_str().is_some_and(|host| matches!(
                                    host,
                                    "localhost" | "127.0.0.1" | "[::1]"
                                )))),
                    "native OAuth origin must be HTTPS or local HTTP"
                );
                Ok(url.origin().ascii_serialization())
            })
            .collect::<anyhow::Result<_>>()?;
        let revision = generation
            .description
            .exports
            .iter()
            .find(|export| {
                export.handle == handle
                    && (export.interface_id == oauth::ID
                        || (export.interface_id == 0
                            && export.interface == "hya.native.v3.provider.OAuth"))
            })
            .map_or(1, |export| export.revision);
        Ok(Arc::new(Self {
            revision,
            peer: Peer::new(&generation),
            _generation: generation,
            handle,
            facts,
            origins: Arc::new(origins),
            flows,
        }))
    }

    async fn run(
        &self,
        login: Option<OAuthLoginRequest>,
        credential: Option<&OAuthCredential>,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError> {
        let loopback = login
            .as_ref()
            .is_some_and(|login| login.loopback || self.facts.loopback_only);
        let host_id = match login {
            Some(_) => Some(load_host_id(
                &crate::version::paths::data_dir()
                    .ok_or_else(|| OAuthError::Config(crate::app::auth::MISSING_DATA_DIR.into()))?,
            )?),
            None => None,
        };
        let mut listener = if loopback {
            Some(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1455)).await?)
        } else {
            None
        };
        let mut data = OperationData::default();
        let credential_token =
            credential.map(|credential| data.insert(credential.refresh_token.clone()));
        let client_id = match credential {
            Some(credential) => credential.client_id.as_deref(),
            None => login.as_ref().and_then(|login| login.client_id.as_deref()),
        };
        let hints = login.as_ref().filter(|_| self.revision >= 3);
        let login_hint = hints.and_then(|login| login.login_hint.clone());
        // Its token is intentionally absent from the OAuthHost secret table.
        let id_token_hint = hints.and_then(|login| login.id_token_hint.as_ref());
        let hint_token = id_token_hint.map(|_| scope_token());
        let (operation, mut guard) = self.operation(http, data, false);
        let (call, client, encoding) = self
            .peer
            .start_async(
                oauth::START,
                Packet::new(p::StartRequest {
                    handle: self.handle,
                    operation: if credential.is_some() {
                        p::OAuthOperation::OauthOperationRefresh
                    } else {
                        p::OAuthOperation::OauthOperationLogin
                    } as i32,
                    loopback,
                    credential_token,
                    redirect_uri: loopback.then(|| {
                        if self.revision >= 3 {
                            "http://127.0.0.1:1455/auth/callback"
                        } else {
                            "http://localhost:1455/auth/callback"
                        }
                        .to_owned()
                    }),
                    client_id: client_id.map(str::to_owned),
                    host_id,
                    login_hint,
                    id_token_hint: hint_token,
                }),
                None,
                guard.context,
            )
            .await
            .map_err(protocol_error)?;
        let mut reply = guard.step(&client, encoding, call, &operation).await?;
        let flow = reply.flow;

        loop {
            use p::o_auth_step_response::Outcome;
            let mut advance = p::AdvanceRequest {
                flow,
                ..Default::default()
            };
            match reply
                .outcome
                .ok_or_else(|| protocol_error("missing native OAuth outcome"))?
            {
                Outcome::Credential(receipt) => {
                    let result = operation
                        .data
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .credential
                        .take()
                        .filter(|(handle, _)| *handle == receipt.credential_handle)
                        .map(|(_, credential)| credential);
                    return result
                        .ok_or_else(|| protocol_error("invalid OAuth credential receipt"));
                }
                Outcome::Revoked(_) => {
                    return Err(protocol_error("unexpected OAuth revocation outcome"));
                }
                Outcome::PollAfterMillis(delay) => {
                    tokio::time::sleep(Duration::from_millis(delay.max(1))).await
                }
                Outcome::Prompt(prompt) => {
                    let login = login
                        .as_ref()
                        .ok_or_else(|| protocol_error("refresh tried to prompt for login"))?;
                    let url = reqwest::Url::parse(&prompt.url)
                        .map_err(|_| protocol_error("invalid OAuth browser URL"))?;
                    if url.scheme() != "https"
                        || !self.origins.contains(&url.origin().ascii_serialization())
                        || !url.username().is_empty()
                        || url.password().is_some()
                        || url.query_pairs().any(|(name, _)| name == "id_token_hint")
                    {
                        return Err(protocol_error("unsafe OAuth browser URL"));
                    }
                    validate_hint_query(&url, &prompt.secret_query, hint_token, client_id)?;
                    eprintln!("Open {url}");
                    if let Some(code) = prompt.verification_code {
                        eprintln!("Enter code {code}");
                    }
                    if login.browser.unwrap_or(prompt.loopback) {
                        let mut browser_url = url;
                        if let Some(hint) =
                            id_token_hint.filter(|_| !prompt.secret_query.is_empty())
                        {
                            browser_url
                                .query_pairs_mut()
                                .append_pair("id_token_hint", hint.expose_secret());
                        }
                        open_browser(browser_url.as_str());
                    }
                    if prompt.loopback {
                        let listener = listener
                            .take()
                            .ok_or_else(|| protocol_error("unexpected OAuth callback"))?;
                        let state = prompt
                            .callback_state
                            .filter(|state| !state.is_empty())
                            .ok_or_else(|| protocol_error("missing OAuth callback state"))?;
                        let (code, params) = callback(listener, &state).await?;
                        advance.redirect_params = params;
                        advance.redirect_token = Some(
                            operation
                                .data
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(code),
                        );
                    }
                }
            }
            reply = guard.advance(advance, &operation).await?;
        }
    }

    fn operation(
        &self,
        http: Arc<dyn OAuthHttpClient>,
        data: OperationData,
        revoking: bool,
    ) -> (Arc<Operation>, FlowGuard<'_>) {
        let context = scope_token();
        let operation = Arc::new(Operation {
            http,
            oauth_type: self.facts.oauth_type.clone(),
            origins: self.origins.clone(),
            revoking,
            data: Mutex::new(data),
        });
        self.flows
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(context, operation.clone());
        (
            operation,
            FlowGuard {
                flow: self,
                context,
                handle: None,
            },
        )
    }

    async fn revoke_session(
        &self,
        credential: &OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<(), OAuthError> {
        use p::o_auth_step_response::Outcome;

        let mut data = OperationData::default();
        let credential_token = data.insert(credential.refresh_token.clone());
        let (operation, mut guard) = self.operation(http, data, true);
        let (call, client, encoding) = self
            .peer
            .start_async(
                oauth::REVOKE,
                Packet::new(p::RevokeRequest {
                    handle: self.handle,
                    credential_token,
                    client_id: credential.client_id.clone(),
                }),
                None,
                guard.context,
            )
            .await
            .map_err(protocol_error)?;
        let mut reply = guard.step(&client, encoding, call, &operation).await?;
        loop {
            match reply.outcome {
                Some(Outcome::Revoked(_)) => return Ok(()),
                Some(Outcome::PollAfterMillis(delay)) => {
                    tokio::time::sleep(Duration::from_millis(delay.max(1))).await;
                    reply = guard
                        .advance(
                            p::AdvanceRequest {
                                flow: reply.flow,
                                ..Default::default()
                            },
                            &operation,
                        )
                        .await?;
                }
                _ => return Err(protocol_error("unexpected OAuth revoke outcome")),
            }
        }
    }
}

struct FlowGuard<'a> {
    flow: &'a Flow,
    context: u64,
    handle: Option<u64>,
}

impl FlowGuard<'_> {
    async fn step(
        &mut self,
        client: &crate::tool_loader::V3Client,
        encoding: u32,
        call: crate::tool_loader::Call,
        operation: &Operation,
    ) -> Result<p::OAuthStepResponse, OAuthError> {
        let reply = self
            .flow
            .peer
            .finish_with::<p::OAuthStepResponse>(client, encoding, call, None)
            .await
            .map_err(protocol_error)?
            .message;
        if let Some(handle) = self.handle {
            if reply.flow != handle {
                return Err(protocol_error("native OAuth changed its flow handle"));
            }
        } else {
            if reply.flow == 0 {
                return Err(protocol_error("native OAuth returned a zero flow handle"));
            }
            self.handle = Some(reply.flow);
            operation
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flow = self.handle;
        }
        Ok(reply)
    }

    async fn advance(
        &mut self,
        request: p::AdvanceRequest,
        operation: &Operation,
    ) -> Result<p::OAuthStepResponse, OAuthError> {
        let (call, client, encoding) = self
            .flow
            .peer
            .start_async(oauth::ADVANCE, Packet::new(request), None, self.context)
            .await
            .map_err(protocol_error)?;
        self.step(&client, encoding, call, operation).await
    }
}

impl Drop for FlowGuard<'_> {
    fn drop(&mut self) {
        self.flow
            .flows
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.context);
        if let Some(flow) = self.handle {
            let _ = self.flow.peer.start_if_loaded(
                oauth::RELEASE,
                Packet::new(p::ReleaseRequest { flow }),
                None,
                0,
            );
        }
    }
}

impl ProviderAuthFlow for Flow {
    fn oauth_type(&self) -> &str {
        &self.facts.oauth_type
    }
    fn default_base_url(&self) -> &str {
        &self.facts.default_base_url
    }
    fn default_model(&self) -> &str {
        &self.facts.default_model
    }
    fn supports_loopback(&self) -> bool {
        self.facts.supports_loopback
    }

    fn supports_revoke(&self) -> bool {
        self.revision >= 3 && self.facts.supports_revoke
    }

    fn revoke<'a>(
        &'a self,
        credential: &'a OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<(), OAuthError>> {
        Box::pin(async move {
            if !self.supports_revoke() || credential.oauth_type != self.facts.oauth_type {
                return Err(protocol_error(
                    "revocation is unsupported for this OAuth credential",
                ));
            }
            tokio::time::timeout(
                Duration::from_secs(60),
                self.revoke_session(credential, http),
            )
            .await
            .map_err(|_| OAuthError::Timeout("native OAuth revocation".into()))?
        })
    }

    fn login<'a>(
        &'a self,
        request: OAuthLoginRequest,
        http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>> {
        Box::pin(async move {
            tokio::time::timeout(request.timeout, self.run(Some(request), None, http))
                .await
                .map_err(|_| OAuthError::Timeout("native OAuth login".into()))?
        })
    }

    fn refresh<'a>(
        &'a self,
        credential: &'a OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>> {
        Box::pin(async move {
            if credential.oauth_type != self.facts.oauth_type {
                return Err(protocol_error(
                    "OAuth credential type does not match the flow",
                ));
            }
            let mut refreshed = tokio::time::timeout(
                Duration::from_secs(60),
                self.run(None, Some(credential), http),
            )
            .await
            .map_err(|_| OAuthError::Timeout("native OAuth refresh".into()))??;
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

fn validate_hint_query(
    url: &reqwest::Url,
    query: &BTreeMap<String, u64>,
    hint_token: Option<u64>,
    client_id: Option<&str>,
) -> Result<(), OAuthError> {
    if query.is_empty() {
        return Ok(());
    }
    if query.len() != 1
        || !hint_token.is_some_and(|token| query.get("id_token_hint") == Some(&token))
    {
        return Err(protocol_error("invalid OAuth browser query token"));
    }
    let has_parameter = |name, expected| {
        url.query_pairs()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value)
            .eq([expected])
    };
    if !client_id
        .filter(|id| !id.is_empty())
        .is_some_and(|id| has_parameter("client_id", id))
        || !has_parameter("response_type", "code")
    {
        return Err(protocol_error(
            "OAuth ID-token hint requires a code authorization request for the selected client",
        ));
    }
    Ok(())
}

fn protocol_error(error: impl std::fmt::Display) -> OAuthError {
    OAuthError::Protocol(error.to_string())
}

fn load_host_id(data_dir: &Path) -> Result<String, OAuthError> {
    let path = data_dir.join("oauth-host-id");
    let io_error =
        |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
    let value = match fs::read_to_string(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(data_dir).map_err(io_error)?;
            let mut file = tempfile::NamedTempFile::new_in(data_dir).map_err(io_error)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(io_error)?;
            }
            let value = uuid::Uuid::new_v4().urn().to_string();
            file.write_all(value.as_bytes()).map_err(io_error)?;
            match file.persist_noclobber(&path) {
                Ok(_) => return Ok(value),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    fs::read_to_string(&path).map_err(io_error)?
                }
                Err(error) => return Err(io_error(error.error).into()),
            }
        }
        Err(error) => return Err(io_error(error).into()),
    };
    if !uuid::Uuid::parse_str(&value).is_ok_and(|id| {
        id.get_version() == Some(uuid::Version::Random)
            && id.get_variant() == uuid::Variant::RFC4122
            && id.urn().to_string() == value
    }) {
        return Err(io_error(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid OAuth host id",
        ))
        .into());
    }
    Ok(value)
}

fn open_browser(url: &str) {
    let command = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let url = url.to_owned();
    tokio::spawn(async move {
        let _ = tokio::process::Command::new(command)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    });
}

async fn callback(
    listener: TcpListener,
    state: &str,
) -> Result<(String, BTreeMap<String, String>), OAuthError> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = Vec::new();
        use tokio::io::AsyncReadExt as _;
        let mut reader = BufReader::new(&mut stream).take(8192);
        let read =
            tokio::time::timeout(Duration::from_secs(5), reader.read_until(b'\n', &mut bytes))
                .await;
        let line = std::str::from_utf8(&bytes)
            .ok()
            .filter(|_| matches!(read, Ok(Ok(_))) && bytes.ends_with(b"\n"));
        let target = line
            .and_then(|line| line.strip_prefix("GET "))
            .and_then(|line| line.split_once(' '))
            .map(|(target, _)| target);
        let url = target
            .filter(|target| target.starts_with("/auth/callback?"))
            .and_then(|target| reqwest::Url::parse(&format!("http://localhost{target}")).ok());
        let mut params: BTreeMap<_, _> = url
            .as_ref()
            .map(|url| url.query_pairs().into_owned().collect())
            .unwrap_or_default();
        let valid = params
            .remove("state")
            .is_some_and(|received| received == state);
        let status = if valid { "200 OK" } else { "400 Bad Request" };
        let body = if valid {
            "OAuth callback received. Return to Hya."
        } else {
            "Invalid OAuth callback."
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        if valid {
            let code = params
                .remove("code")
                .filter(|code| !code.is_empty())
                .ok_or_else(|| match params.get("error") {
                    Some(error) => protocol_error(format!(
                        "OAuth callback did not grant authorization: {error}"
                    )),
                    None => protocol_error("OAuth callback did not grant authorization"),
                })?;
            return Ok((code, params));
        }
    }
}

fn extract_jwt_account_id(claims: &Value) -> Option<String> {
    let nested = claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let top = claims
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    nested.or(top).map(str::to_owned)
}

fn extract_jwt_exp_secs(claims: &Value) -> Option<i64> {
    claims.get("exp").and_then(Value::as_i64).filter(|&v| v > 0)
}

fn jwt_account_id(token: Option<&str>) -> Option<String> {
    decode_jwt_payload(token?).and_then(|claims| extract_jwt_account_id(&claims))
}

fn jwt_exp_millis(token: Option<&str>) -> Option<i64> {
    decode_jwt_payload(token?)
        .and_then(|claims| extract_jwt_exp_secs(&claims))
        .and_then(|secs| secs.checked_mul(1_000))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn id_token_hint_requires_one_parameter_and_the_selected_authorization_client() {
        let url = |query: &str| {
            reqwest::Url::parse(&format!("https://example.invalid/authorize?{query}")).unwrap()
        };
        let valid = url("response_type=code&client_id=client%2B1");
        let hint = BTreeMap::from([("id_token_hint".into(), 42)]);
        assert!(validate_hint_query(&valid, &hint, Some(42), Some("client+1")).is_ok());
        for query in [
            BTreeMap::from([("other".into(), 42)]),
            BTreeMap::from([("id_token_hint".into(), 42), ("extra".into(), 42)]),
            BTreeMap::from([("id_token_hint".into(), 43)]),
        ] {
            assert!(validate_hint_query(&valid, &query, Some(42), Some("client+1")).is_err());
        }
        for query in [
            "response_type=code",
            "response_type=code&client_id=other",
            "response_type=code&client_id=client%2B1&client_id=other",
            "client_id=client%2B1",
            "response_type=token&client_id=client%2B1",
        ] {
            assert!(
                validate_hint_query(&url(query), &hint, Some(42), Some("client+1")).is_err(),
                "{query}"
            );
        }
        assert!(validate_hint_query(&valid, &hint, Some(42), None).is_err());
    }

    #[test]
    fn oauth_host_id_is_stable_private_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let id = load_host_id(dir.path()).unwrap();
        assert_eq!(load_host_id(dir.path()).unwrap(), id);
        let uuid = uuid::Uuid::parse_str(&id).unwrap();
        assert_eq!(uuid.get_version(), Some(uuid::Version::Random));
        assert_eq!(uuid.urn().to_string(), id);

        let path = dir.path().join("oauth-host-id");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(&path, "invalid-id").unwrap();
        let error = load_host_id(dir.path()).unwrap_err().to_string();
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert_eq!(fs::read_to_string(path).unwrap(), "invalid-id");
    }

    #[tokio::test]
    async fn oauth_callback_reports_provider_error() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        client
            .write_all(b"GET /auth/callback?state=known&error=access_denied HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let error = callback(listener, "known").await.unwrap_err().to_string();
        assert!(error.contains("access_denied"), "{error}");
    }

    fn make_jwt(claims: &Value) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn jwt_helpers_extract_chatgpt_account_id_and_exp() {
        let token = make_jwt(&serde_json::json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct_123" },
            "exp": 1_900_000_000
        }));
        assert_eq!(jwt_account_id(Some(&token)).as_deref(), Some("acct_123"));
        assert_eq!(jwt_exp_millis(Some(&token)), Some(1_900_000_000_000));
        assert_eq!(jwt_account_id(Some("opaque-token")), None);
        assert_eq!(jwt_exp_millis(Some("opaque-token")), None);
    }
}
