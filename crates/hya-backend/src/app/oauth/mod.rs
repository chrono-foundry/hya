//! Interactive OAuth login and token refresh for subscription providers.
//!
//! Each OAuth type is a [`hya_provider::ProviderAuthFlow`] registered with its
//! provider kind; this module runs a flow's login and stores the credential.

mod ensure;
mod models_catalog;

use crate::app::provider_kinds::ProviderKinds;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hya_provider::OAuthLoginRequest;

use crate::app::auth::{AuthCredential, JsonFileCredentialStore};
use crate::app::config;

pub(crate) use ensure::{OAuthStatus, oauth_status_in};
pub(crate) use ensure::{ensure_access_token_cached, force_refresh_access_token_cached};
pub(crate) use models_catalog::fetch_oauth_models;

pub(crate) use hya_provider::OAuthError;

/// Unverified JWT payload claims, for reading non-secret facts out of a token.
pub(crate) fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The `email` claim of an ID token, for showing which account is signed in.
pub(crate) fn id_token_email(id_token: &str) -> Option<String> {
    Some(
        decode_jwt_payload(id_token)?
            .get("email")?
            .as_str()?
            .to_owned(),
    )
}

/// Options for `oauth login`.
#[derive(Debug, Clone)]
pub(crate) struct OAuthLoginOptions {
    /// Provider id written under `providers.<id>` and as a key in `auth.json`.
    pub provider: String,
    /// OAuth type of the registered flow to run (`--type`).
    pub oauth_type: String,
    /// Saved account to sign in again (`--account`); its issued client id is
    /// reused. `None` signs in a new or existing account with a new client.
    pub account: Option<u32>,
    /// Use a localhost callback instead of the flow's default (`--loopback`).
    pub loopback: bool,
    /// `--browser` (`Some(true)`) or `--no-browser` (`Some(false)`); `None`
    /// keeps the flow's default.
    pub browser: Option<bool>,
    /// Optional model id to register on the provider after login.
    pub model: Option<String>,
    /// Optional inference base URL override for the provider route.
    pub base_url: Option<String>,
    /// Override the data directory containing `auth.json` (tests).
    pub auth_dir: Option<PathBuf>,
    /// Override config path (tests).
    pub config_path: Option<PathBuf>,
    /// Overall interactive flow deadline.
    pub timeout: Duration,
}

/// Result of a successful OAuth login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthLoginResult {
    /// Provider id that was written.
    pub provider: String,
    /// OAuth type of the flow that completed.
    pub oauth_type: String,
    /// Config `kind` written for the provider.
    pub kind: String,
    /// Path of the shared `auth.json` credential file.
    pub auth_path: PathBuf,
    /// Saved account id within the provider; now the active account.
    pub account: u32,
    /// Path of the updated `config.yaml`.
    pub config_path: PathBuf,
    /// Inference base URL registered for the provider.
    pub base_url: String,
    /// Preferred model for display after login; never persisted by login.
    pub model: String,
    /// Live catalog rows shown to the caller; never written into `config.yaml`.
    pub models: Vec<String>,
    /// True when `models` came from a live catalog fetch.
    pub models_from_catalog: bool,
}

pub(crate) fn legacy_codex_hint(provider: &str) -> String {
    format!(
        "`openai-codex` has been retired; install and enable `hya/openai-oauth`, then run `hya auth login {provider} --oauth chatgpt-plan` to use provider kind `openai-chatgpt`"
    )
}

/// Run the interactive login of the flow `kinds` registers for
/// `options.oauth_type`, save the credential, and declare the provider.
pub(crate) async fn login(
    options: OAuthLoginOptions,
    kinds: &ProviderKinds,
) -> Result<OAuthLoginResult, OAuthError> {
    let provider = options.provider.trim();
    if provider.is_empty() {
        return Err(OAuthError::Protocol(
            "provider name must not be empty".into(),
        ));
    }
    validate_provider_id(provider)?;
    if options.oauth_type == "openai-codex" {
        return Err(OAuthError::Config(legacy_codex_hint(provider)));
    }
    let Some(hya_provider::OAuthKind { protocol, flow }) = kinds.oauth_kind(&options.oauth_type)
    else {
        let supported = kinds.oauth_types().collect::<Vec<_>>().join(", ");
        let unavailable = config::unavailable_provider_bundles(kinds);
        let detail = if supported.is_empty() {
            format!(
                "unknown OAuth type `{}`; no OAuth types are registered in the active bundle selection{unavailable}",
                options.oauth_type
            )
        } else {
            format!(
                "unknown OAuth type `{}`; supported: {supported}{unavailable}",
                options.oauth_type
            )
        };
        return Err(OAuthError::Protocol(detail));
    };
    if options.loopback && !flow.supports_loopback() {
        return Err(OAuthError::Protocol(format!(
            "--loopback is not supported for --type {}",
            flow.oauth_type()
        )));
    }

    let auth_path = options
        .auth_dir
        .as_deref()
        .map(crate::app::auth::auth_file_in)
        .or_else(crate::app::auth::auth_file_path)
        .ok_or_else(|| OAuthError::Config(crate::app::auth::MISSING_DATA_DIR.into()))?;
    let store = JsonFileCredentialStore::new(auth_path.clone());
    // An issued client id belongs to one user and workspace, so only a named
    // account reuses it; any other login is a new registration.
    let selected = match options.account {
        Some(id) => {
            let account = store
                .accounts(provider)?
                .into_iter()
                .find(|account| account.id == id)
                .ok_or_else(|| {
                    OAuthError::Config(format!(
                        "`{provider}` has no account {id} (see `hya auth list`)"
                    ))
                })?;
            Some(account)
        }
        None => None,
    };
    let (client_id, login_hint, id_token_hint, identity) = match selected.as_ref() {
        Some(account) => match &account.credential {
            AuthCredential::OAuth(oauth) if oauth.oauth_type == flow.oauth_type() => (
                oauth.client_id.clone(),
                oauth.id_token.as_deref().and_then(id_token_email),
                oauth.id_token.clone().map(hya_provider::SecretString::new),
                crate::app::auth::account_identity(oauth),
            ),
            AuthCredential::SignedOut(saved) if saved.oauth_type == flow.oauth_type() => (
                Some(saved.client_id.clone()),
                saved.email.clone(),
                None,
                saved.account_id.clone().or_else(|| saved.email.clone()),
            ),
            AuthCredential::OAuth(oauth) if oauth.oauth_type == "openai-codex" => {
                return Err(OAuthError::Config(legacy_codex_hint(provider)));
            }
            AuthCredential::SignedOut(saved) if saved.oauth_type == "openai-codex" => {
                return Err(OAuthError::Config(legacy_codex_hint(provider)));
            }
            _ => {
                return Err(OAuthError::Config(format!(
                    "account {} of `{provider}` is not a {} account",
                    account.id,
                    flow.oauth_type()
                )));
            }
        },
        None => (None, None, None, None),
    };
    let http = ensure::default_oauth_http()?;
    let credential = flow
        .login(
            OAuthLoginRequest {
                client_id,
                login_hint,
                id_token_hint,
                loopback: options.loopback,
                browser: options.browser,
                timeout: options.timeout,
            },
            http,
        )
        .await?;

    let auth_cred = AuthCredential::OAuth(credential.clone());
    let account = match selected {
        Some(account) => {
            let id = account.id;
            // Signing in again must return the selected account's identity;
            // only an account saved without one cannot be checked.
            if let Some(was) = identity {
                let now = crate::app::auth::account_identity(&credential);
                if now.as_ref() != Some(&was) {
                    let now = now.unwrap_or_else(|| "an unidentified account".to_owned());
                    return Err(OAuthError::Protocol(format!(
                        "signed in as `{now}`, but account {id} of `{provider}` is `{was}`; nothing was saved. Sign in as `{was}`, or omit --account to add an account"
                    )));
                }
            }
            if !store.replace_account(provider, id, &auth_cred)? {
                return Err(OAuthError::Protocol(format!(
                    "account {id} of `{provider}` was removed during login; nothing was saved"
                )));
            }
            id
        }
        None => store.save(provider, &auth_cred)?,
    };

    let base_url = options
        .base_url
        .clone()
        .unwrap_or_else(|| flow.default_base_url().to_string());
    let preferred_model = options
        .model
        .clone()
        .unwrap_or_else(|| flow.default_model().to_string());
    let config_path = options
        .config_path
        .clone()
        .unwrap_or_else(config::expected_config_path);

    // A login-time fetch may improve the confirmation output, but it is never
    // persisted. An empty provider list remains eligible for startup discovery.
    let preview = if let Some(codec) = kinds.host_codec(protocol.kind()) {
        models_catalog::preview_models_from_outcome(
            hya_provider::http::host_codec::discover(
                codec.as_ref(),
                &base_url,
                Some(hya_provider::RouteCredential::new(
                    credential.access_token.clone(),
                    credential.account_id.clone(),
                )),
                &Default::default(),
            )
            .await,
        )
    } else {
        fetch_oauth_models(
            Arc::clone(protocol),
            &credential.access_token,
            credential.account_id.as_deref(),
            &base_url,
        )
        .await
    };
    let (model_ids, models_from_catalog) = match preview {
        Ok(models) if !models.is_empty() => (
            models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
            true,
        ),
        Ok(_) => {
            eprintln!("hya: model catalog was empty; startup will discover it again");
            (Vec::new(), false)
        }
        Err(err) => {
            eprintln!("hya: could not fetch model catalog ({err}); startup will retry discovery");
            (Vec::new(), false)
        }
    };
    let model = model_ids.first().cloned().unwrap_or(preferred_model);

    let kind = protocol.kind().to_string();
    config::upsert_oauth_provider(&config_path, provider, &kind, &base_url)
        .map_err(|e| OAuthError::Config(e.to_string()))?;

    Ok(OAuthLoginResult {
        provider: provider.to_string(),
        oauth_type: flow.oauth_type().to_string(),
        kind,
        auth_path,
        account,
        config_path,
        base_url,
        model,
        models: model_ids,
        models_from_catalog,
    })
}

/// Attempt remote revocation, then finish local sign-out and return any warning.
pub(crate) async fn logout(
    account: crate::app::auth::AccountLogout<'_>,
    forget: bool,
    kinds: Option<&ProviderKinds>,
) -> std::io::Result<Option<&'static str>> {
    logout_with_http(account, forget, kinds, ensure::default_oauth_http).await
}

pub(crate) async fn logout_with_http(
    account: crate::app::auth::AccountLogout<'_>,
    forget: bool,
    kinds: Option<&ProviderKinds>,
    http: impl FnOnce() -> Result<Arc<dyn hya_provider::OAuthHttpClient>, OAuthError>,
) -> std::io::Result<Option<&'static str>> {
    let mut warning = None;
    if let Some(credential) = account.credential().oauth() {
        let flow = kinds
            .and_then(|kinds| kinds.auth_flow(&credential.oauth_type))
            .filter(|flow| flow.supports_revoke());
        let confirmed = if let Some(flow) = flow
            && let Ok(http) = http()
        {
            flow.revoke(credential, http).await.is_ok()
        } else {
            false
        };
        if !confirmed {
            warning = Some(
                "remote revocation was not confirmed. You can disconnect the app in ChatGPT Settings.",
            );
        }
    }
    account.finish(forget)?;
    Ok(warning)
}

fn validate_provider_id(provider: &str) -> Result<(), OAuthError> {
    crate::app::auth::validate_provider_id(provider)
        .map_err(|e| OAuthError::Protocol(e.to_string()))
}

/// Parse stored RFC3339 expiry.
pub(crate) fn parse_expires_at(raw: &str) -> Result<time::OffsetDateTime, OAuthError> {
    time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
        .map_err(|e| OAuthError::Protocol(format!("invalid expires_at '{raw}': {e}")))
}

/// True when the access token should be refreshed (within `skew` of expiry).
pub(crate) fn is_expired(expires_at: &str, skew: Duration) -> Result<bool, OAuthError> {
    let expires = parse_expires_at(expires_at)?;
    let skew = time::Duration::try_from(skew)
        .map_err(|_| OAuthError::Protocol("invalid refresh skew".into()))?;
    let threshold = expires - skew;
    Ok(time::OffsetDateTime::now_utc() >= threshold)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;

    #[test]
    fn expiry_within_the_skew_counts_as_expired() {
        let format = |offset: time::Duration| {
            (time::OffsetDateTime::now_utc() + offset)
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        };
        let skew = Duration::from_secs(60);
        assert!(!is_expired(&format(time::Duration::hours(1)), skew).unwrap());
        assert!(is_expired(&format(time::Duration::seconds(30)), skew).unwrap());
        assert!(is_expired("not a time", skew).is_err());
    }

    struct CustomProtocol;
    impl hya_provider::Protocol for CustomProtocol {
        fn kind(&self) -> &str {
            "acme-wire"
        }
        fn aliases(&self) -> &[&str] {
            &["acme-wire-alias"]
        }
        fn description(&self) -> &str {
            "test"
        }
        fn encode(
            &self,
            req: &hya_provider::CompletionRequest,
        ) -> Result<serde_json::Value, hya_provider::ProviderError> {
            hya_provider::OpenAiChatProtocol.encode(req)
        }
        fn decoder(
            &self,
            s: hya_domain::SessionId,
            m: hya_domain::MessageId,
            r: Option<hya_provider::ReasoningEffort>,
        ) -> Box<dyn hya_provider::Decoder> {
            hya_provider::OpenAiChatProtocol.decoder(s, m, r)
        }
    }
    struct CustomFlow {
        expected_client_id: Option<&'static str>,
        expected_email: Option<&'static str>,
        expected_id_token: Option<&'static str>,
        /// Account id of the credential the login returns (`""`: none); `None` stops it.
        signs_in: Option<&'static str>,
    }
    impl hya_provider::ProviderAuthFlow for CustomFlow {
        fn oauth_type(&self) -> &str {
            "acme-sso"
        }
        fn default_base_url(&self) -> &str {
            "https://acme.example/v1"
        }
        fn default_model(&self) -> &str {
            "m"
        }
        fn login<'a>(
            &'a self,
            req: OAuthLoginRequest,
            _http: Arc<dyn hya_provider::OAuthHttpClient>,
        ) -> BoxFuture<'a, Result<hya_provider::OAuthCredential, OAuthError>> {
            Box::pin(async move {
                use hya_provider::ExposeSecret as _;
                assert_eq!(req.client_id.as_deref(), self.expected_client_id);
                assert_eq!(req.login_hint.as_deref(), self.expected_email);
                assert_eq!(
                    req.id_token_hint
                        .as_ref()
                        .map(|token| token.expose_secret().as_str()),
                    self.expected_id_token
                );
                if let Some(token) = self.expected_id_token {
                    assert!(!format!("{req:?}").contains(token));
                }
                let account = self
                    .signs_in
                    .ok_or_else(|| OAuthError::Protocol("fixture login stopped".into()))?;
                let mut credential = acme_credential(account, req.client_id);
                credential.account_id = Some(account.to_owned()).filter(|id| !id.is_empty());
                Ok(credential)
            })
        }
        fn refresh<'a>(
            &'a self,
            c: &'a hya_provider::OAuthCredential,
            _http: Arc<dyn hya_provider::OAuthHttpClient>,
        ) -> BoxFuture<'a, Result<hya_provider::OAuthCredential, OAuthError>> {
            Box::pin(async move { Ok(c.clone()) })
        }
    }

    fn acme_credential(account: &str, client_id: Option<String>) -> hya_provider::OAuthCredential {
        hya_provider::OAuthCredential {
            oauth_type: "acme-sso".into(),
            client_id,
            access_token: format!("access-{account}"),
            refresh_token: "refresh".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            account_id: Some(account.into()),
            id_token: None,
        }
    }

    fn kinds(expected_client_id: Option<&'static str>) -> ProviderKinds {
        kinds_signing_in(expected_client_id, None)
    }

    fn kinds_signing_in(
        expected_client_id: Option<&'static str>,
        signs_in: Option<&'static str>,
    ) -> ProviderKinds {
        kinds_with_flow(CustomFlow {
            expected_client_id,
            expected_email: None,
            expected_id_token: None,
            signs_in,
        })
    }

    fn kinds_with_flow(flow: CustomFlow) -> ProviderKinds {
        let mut kinds = ProviderKinds::core();
        kinds
            .register(
                "acme/provider",
                hya_provider::ProviderKindEntry {
                    protocol: Arc::new(CustomProtocol),
                    auth_flow: Some(Arc::new(flow)),
                },
            )
            .unwrap();
        kinds
    }

    #[tokio::test]
    async fn unknown_oauth_type_error_lists_registered_oauth_types_not_protocol_labels() {
        let kinds = kinds(None);
        let err = login(
            OAuthLoginOptions {
                provider: "acme".into(),
                oauth_type: "wrong-type".into(),
                account: None,
                loopback: false,
                browser: None,
                model: None,
                base_url: None,
                auth_dir: None,
                config_path: None,
                timeout: Duration::from_secs(5),
            },
            &kinds,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("acme-sso"), "must list --type value: {msg}");
        assert!(
            !msg.contains("acme-wire"),
            "must not list protocol label/alias: {msg}"
        );
        assert!(
            !msg.contains("acme-wire-alias"),
            "must not list protocol alias: {msg}"
        );
    }

    #[tokio::test]
    async fn oauth_login_reuses_the_client_id_of_the_named_account_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(crate::app::auth::auth_file_in(dir.path()));
        for (oauth_type, account_id) in [("acme-sso", "alice"), ("other-sso", "bob")] {
            store
                .save(
                    "acme",
                    &AuthCredential::OAuth(hya_provider::OAuthCredential {
                        oauth_type: oauth_type.into(),
                        client_id: Some(format!("client-{account_id}")),
                        access_token: "access".into(),
                        refresh_token: "refresh".into(),
                        expires_at: "2030-01-01T00:00:00Z".into(),
                        account_id: Some(account_id.into()),
                        id_token: None,
                    }),
                )
                .unwrap();
        }
        for (provider, account, expected_client_id, error) in [
            (
                "acme",
                Some(1),
                Some("client-alice"),
                "fixture login stopped",
            ),
            ("acme", None, None, "fixture login stopped"),
            (
                "acme",
                Some(2),
                None,
                "account 2 of `acme` is not a acme-sso account",
            ),
            ("acme", Some(3), None, "`acme` has no account 3"),
            ("another", Some(1), None, "`another` has no account 1"),
        ] {
            let err = login(
                OAuthLoginOptions {
                    provider: provider.into(),
                    oauth_type: "acme-sso".into(),
                    account,
                    loopback: false,
                    browser: None,
                    model: None,
                    base_url: None,
                    auth_dir: Some(dir.path().to_owned()),
                    config_path: None,
                    timeout: Duration::from_secs(5),
                },
                &kinds(expected_client_id),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(error), "{account:?}: {err}");
        }
    }

    #[tokio::test]
    async fn saved_login_supplies_hints_according_to_sign_in_state_and_checks_identity() {
        const TOKEN: &str = "e30.eyJlbWFpbCI6ImFsaWNlQGV4YW1wbGUuaW52YWxpZCJ9.sig";
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(crate::app::auth::auth_file_in(dir.path()));
        let mut alice = acme_credential("alice", Some("client-alice".into()));
        alice.id_token = Some(TOKEN.into());
        store.save("acme", &AuthCredential::OAuth(alice)).unwrap();
        let options = |account| OAuthLoginOptions {
            provider: "acme".into(),
            oauth_type: "acme-sso".into(),
            account,
            loopback: false,
            browser: None,
            model: None,
            base_url: None,
            auth_dir: Some(dir.path().to_owned()),
            config_path: None,
            timeout: Duration::from_secs(5),
        };
        for (account, signed_in) in [(None, true), (Some(1), true), (Some(1), false)] {
            if !signed_in {
                store
                    .begin_logout("acme", 1)
                    .unwrap()
                    .unwrap()
                    .finish(false)
                    .unwrap();
            }
            let result = login(
                options(account),
                &kinds_with_flow(CustomFlow {
                    expected_client_id: account.map(|_| "client-alice"),
                    expected_email: account.map(|_| "alice@example.invalid"),
                    expected_id_token: account.filter(|_| signed_in).map(|_| TOKEN),
                    signs_in: (!signed_in).then_some("bob"),
                }),
            )
            .await
            .unwrap_err();
            let expected = if signed_in {
                "fixture login stopped"
            } else {
                "signed in as `bob`, but account 1 of `acme` is `alice`"
            };
            assert!(result.to_string().contains(expected), "{result}");
        }
        assert!(!store.load("acme").unwrap().unwrap().signed_in());
        let result = login(
            OAuthLoginOptions {
                config_path: Some(dir.path().join("config.toml")),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                ..options(Some(1))
            },
            &kinds_with_flow(CustomFlow {
                expected_client_id: Some("client-alice"),
                expected_email: Some("alice@example.invalid"),
                expected_id_token: None,
                signs_in: Some("alice"),
            }),
        )
        .await
        .unwrap();
        assert_eq!(result.account, 1);
        assert!(store.accounts("acme").unwrap()[0].active);
        assert!(store.load("acme").unwrap().unwrap().signed_in());
        let registrations: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("auth-registrations.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(registrations, serde_json::json!({}));
    }

    #[tokio::test]
    async fn named_account_login_rejects_a_different_identity_and_keeps_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(crate::app::auth::auth_file_in(dir.path()));
        let alice = AuthCredential::OAuth(acme_credential("alice", Some("client-alice".into())));
        store.save("acme", &alice).unwrap();
        let err = login(
            OAuthLoginOptions {
                provider: "acme".into(),
                oauth_type: "acme-sso".into(),
                account: Some(1),
                loopback: false,
                browser: None,
                model: None,
                base_url: None,
                auth_dir: Some(dir.path().to_owned()),
                config_path: None,
                timeout: Duration::from_secs(5),
            },
            &kinds_signing_in(Some("client-alice"), Some("bob")),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains(
                "signed in as `bob`, but account 1 of `acme` is `alice`; nothing was saved"
            ),
            "{err}"
        );
        assert_eq!(store.accounts("acme").unwrap().len(), 1);
        assert_eq!(store.load("acme").unwrap(), Some(alice.clone()));

        // A sign-in that reports no identity cannot prove it is the same account.
        let err = login(
            OAuthLoginOptions {
                provider: "acme".into(),
                oauth_type: "acme-sso".into(),
                account: Some(1),
                loopback: false,
                browser: None,
                model: None,
                base_url: None,
                auth_dir: Some(dir.path().to_owned()),
                config_path: None,
                timeout: Duration::from_secs(5),
            },
            &kinds_signing_in(Some("client-alice"), Some("")),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("signed in as `an unidentified account`, but account 1"),
            "{err}"
        );
        assert_eq!(store.load("acme").unwrap(), Some(alice));
    }
}
