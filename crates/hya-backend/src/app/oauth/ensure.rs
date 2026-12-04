//! Load OAuth credentials and refresh access tokens when near expiry.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hya_provider::{OAuthHttpClient, ProviderAuthFlow, ReqwestOAuthHttpClient, SecretString};

use crate::app::auth::{AuthCredential, CachedAuth, OAuthCredential, cached_auth};

use super::{OAuthError, is_expired};

const DEFAULT_SKEW: time::Duration = time::Duration::minutes(5);

pub(super) fn default_oauth_http() -> Result<Arc<dyn OAuthHttpClient>, OAuthError> {
    static CLIENT: OnceLock<Arc<dyn OAuthHttpClient>> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(Arc::clone(client));
    }
    let built: Arc<dyn OAuthHttpClient> = Arc::new(ReqwestOAuthHttpClient::new()?);
    Ok(Arc::clone(CLIENT.get_or_init(|| built)))
}

/// Non-secret facts about one saved credential, for `hya auth list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthStatus {
    /// Provider id the credential is saved under.
    pub provider: String,
    /// Account id within the provider.
    pub account: u32,
    /// Whether requests to the provider use this account.
    pub active: bool,
    /// Whether this account has credentials.
    pub signed_in: bool,
    /// `api` or `oauth`.
    pub kind: String,
    /// OAuth type, for OAuth credentials.
    pub oauth_type: Option<String>,
    /// RFC 3339 access-token expiry, for OAuth credentials.
    pub expires_at: Option<String>,
    /// Whether the access token has expired.
    pub expired: bool,
    /// Account id the flow saved, for OAuth credentials.
    pub account_id: Option<String>,
    /// `email` claim of the saved ID token, when there is one.
    pub email: Option<String>,
}

/// Ensure a valid access token for `provider` in the user data directory,
/// refreshing through `flow` if needed.
///
/// Runs asynchronously so dropping/cancelling the calling stream future
/// aborts the refresh immediately without blocking a Tokio worker.
pub(crate) async fn ensure_access_token(
    provider: &str,
    flow: &dyn ProviderAuthFlow,
) -> Result<SecretString, OAuthError> {
    let dir = crate::app::auth::auth_dir()
        .ok_or_else(|| OAuthError::Config(crate::app::auth::MISSING_DATA_DIR.into()))?;
    ensure_access_token_in(&dir, provider, flow).await
}

/// Ensure a valid access token under an explicit data directory.
pub(crate) async fn ensure_access_token_in(
    dir: &Path,
    provider: &str,
    flow: &dyn ProviderAuthFlow,
) -> Result<SecretString, OAuthError> {
    ensure_access_token_cached(&cached_auth(dir), provider, flow).await
}

pub(crate) async fn ensure_access_token_cached(
    auth: &CachedAuth,
    provider: &str,
    flow: &dyn ProviderAuthFlow,
) -> Result<SecretString, OAuthError> {
    let cred = match auth.credential(provider, false)? {
        Some(credential) => Some(credential),
        None => auth.credential(provider, true)?,
    }
    .ok_or_else(|| needs_login(provider, flow.oauth_type()))?;

    match cred.credential() {
        AuthCredential::Api { token } => Ok(SecretString::new(token.clone())),
        AuthCredential::SignedOut(_) => unreachable!("cached usable credential"),
        AuthCredential::OAuth(oauth) => {
            verify_oauth_type(provider, flow.oauth_type(), &oauth.oauth_type)?;
            if !cred.expired(DEFAULT_SKEW)? {
                return Ok(SecretString::new(oauth.access_token.clone()));
            }
            refresh_and_store(
                auth,
                provider,
                flow.oauth_type(),
                None,
                |latest| async move {
                    refresh_credential(provider, &latest, flow, default_oauth_http()?).await
                },
            )
            .await
        }
    }
}

/// Force-refresh `provider`'s access token, bypassing the expiry skew check.
///
/// Entry point for the 401/403 auth-recovery level: the upstream just rejected
/// the credential we resolved, so freshness by local clock no longer matters.
/// Concurrent refreshes of the same provider share one request.
pub(crate) async fn force_refresh_access_token(
    provider: &str,
    stale_access_token: &str,
    flow: &dyn ProviderAuthFlow,
) -> Result<SecretString, OAuthError> {
    let dir = crate::app::auth::auth_dir()
        .ok_or_else(|| OAuthError::Config(crate::app::auth::MISSING_DATA_DIR.into()))?;
    force_refresh_access_token_in(&dir, provider, stale_access_token, flow).await
}

/// [`force_refresh_access_token`] under an explicit data directory.
pub(crate) async fn force_refresh_access_token_in(
    dir: &Path,
    provider: &str,
    stale_access_token: &str,
    flow: &dyn ProviderAuthFlow,
) -> Result<SecretString, OAuthError> {
    force_refresh_access_token_cached(&cached_auth(dir), provider, stale_access_token, flow).await
}

pub(crate) async fn force_refresh_access_token_cached(
    auth: &CachedAuth,
    provider: &str,
    stale_access_token: &str,
    flow: &dyn ProviderAuthFlow,
) -> Result<SecretString, OAuthError> {
    refresh_and_store(auth, provider, flow.oauth_type(), Some(stale_access_token), |latest| async move {
        refresh_credential(provider, &latest, flow, default_oauth_http()?).await
    }).await
}

fn verify_oauth_type(provider: &str, expected: &str, actual: &str) -> Result<(), OAuthError> {
    if actual != expected {
        return Err(OAuthError::TypeMismatch {
            provider: provider.to_string(),
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

fn needs_login(provider: &str, oauth_type: &str) -> OAuthError {
    OAuthError::NeedsLogin {
        provider: provider.to_owned(),
        oauth_type: oauth_type.to_owned(),
        reason: "no saved credentials".into(),
    }
}

#[cfg(test)]
async fn force_refresh_with<F, Fut>(
    dir: &Path,
    provider: &str,
    stale_access_token: &str,
    expected_oauth_type: &str,
    network_refresh: F,
) -> Result<SecretString, OAuthError>
where
    F: FnOnce(OAuthCredential) -> Fut,
    Fut: std::future::Future<Output = Result<OAuthCredential, OAuthError>>,
{
    refresh_and_store(
        &cached_auth(dir),
        provider,
        expected_oauth_type,
        Some(stale_access_token),
        network_refresh,
    )
    .await
}

async fn refresh_and_store<F, Fut>(
    auth: &CachedAuth,
    provider: &str,
    expected_oauth_type: &str,
    stale_access_token: Option<&str>,
    network_refresh: F,
) -> Result<SecretString, OAuthError>
where
    F: FnOnce(OAuthCredential) -> Fut,
    Fut: std::future::Future<Output = Result<OAuthCredential, OAuthError>>,
{
    let pending = auth.refresh_lock(provider);
    let _guard = pending.lock().await;
    let latest = auth
        .credential(provider, stale_access_token.is_some())?
        .ok_or_else(|| needs_login(provider, expected_oauth_type))?;
    let oauth = match latest.credential() {
        AuthCredential::Api { token } => return Ok(SecretString::new(token.clone())),
        AuthCredential::OAuth(oauth) => oauth,
        AuthCredential::SignedOut(_) => unreachable!("cached usable credential"),
    };
    verify_oauth_type(provider, expected_oauth_type, &oauth.oauth_type)?;
    let needs_refresh = match stale_access_token {
        Some(stale) => stale == oauth.access_token,
        None => latest.expired(DEFAULT_SKEW)?,
    };
    if !needs_refresh {
        return Ok(SecretString::new(oauth.access_token.clone()));
    }

    let outcome = match network_refresh(oauth.clone()).await {
        Ok(refreshed) => {
            verify_oauth_type(provider, expected_oauth_type, &refreshed.oauth_type)?;
            let access = SecretString::new(refreshed.access_token.clone());
            if auth.store().save_refresh(provider, oauth, refreshed)? {
                return Ok(access);
            }
            needs_login(provider, expected_oauth_type)
        }
        Err(error @ OAuthError::NeedsLogin { .. }) => error,
        Err(error) => return Err(error),
    };

    // Login/logout can race the HTTP request in another process.
    match auth
        .credential(provider, true)?
        .as_deref()
        .map(|entry| entry.credential())
    {
        Some(AuthCredential::Api { token }) => Ok(SecretString::new(token.clone())),
        Some(AuthCredential::OAuth(current)) => {
            verify_oauth_type(provider, expected_oauth_type, &current.oauth_type)?;
            if current.access_token != oauth.access_token {
                return Ok(SecretString::new(current.access_token.clone()));
            }
            Err(outcome)
        }
        Some(AuthCredential::SignedOut(_)) => unreachable!("cached usable credential"),
        None => Err(outcome),
    }
}

async fn refresh_credential(
    provider: &str,
    oauth: &OAuthCredential,
    flow: &dyn ProviderAuthFlow,
    http: Arc<dyn OAuthHttpClient>,
) -> Result<OAuthCredential, OAuthError> {
    verify_oauth_type(provider, flow.oauth_type(), &oauth.oauth_type)?;
    match flow.refresh(oauth, http).await {
        Ok(mut cred) => {
            verify_oauth_type(provider, flow.oauth_type(), &cred.oauth_type)?;
            // Preserve account_id if refresh response omitted id_token claims.
            if cred.account_id.is_none() {
                cred.account_id = oauth.account_id.clone();
            }
            Ok(cred)
        }
        Err(OAuthError::NeedsLogin {
            oauth_type, reason, ..
        }) => Err(OAuthError::NeedsLogin {
            provider: provider.to_string(),
            oauth_type,
            reason,
        }),
        Err(OAuthError::TypeMismatch {
            expected, actual, ..
        }) => Err(OAuthError::TypeMismatch {
            provider: provider.to_string(),
            expected,
            actual,
        }),
        Err(OAuthError::Entitlement { detail, .. }) => Err(OAuthError::Entitlement {
            provider: provider.to_string(),
            detail,
        }),
        Err(other) => Err(other),
    }
}

/// One row per saved account, for one or all providers under `dir`.
pub(crate) fn oauth_status_in(
    dir: &Path,
    provider: Option<&str>,
) -> Result<Vec<OAuthStatus>, OAuthError> {
    let providers = if let Some(p) = provider {
        vec![p.to_string()]
    } else {
        crate::app::auth::list_tokens_in(dir)?
    };
    let mut out = Vec::new();
    for p in providers {
        for account in crate::app::auth::accounts_in(dir, &p)? {
            let mut status = OAuthStatus {
                provider: p.clone(),
                account: account.id,
                active: account.active,
                signed_in: account.credential.signed_in(),
                kind: "api".into(),
                oauth_type: None,
                expires_at: None,
                expired: false,
                account_id: None,
                email: None,
            };
            match account.credential {
                AuthCredential::OAuth(oauth) => {
                    status.kind = "oauth".into();
                    status.expired =
                        is_expired(&oauth.expires_at, Duration::from_secs(0)).unwrap_or(true);
                    status.email = oauth.id_token.as_deref().and_then(super::id_token_email);
                    status.oauth_type = Some(oauth.oauth_type);
                    status.expires_at = Some(oauth.expires_at);
                    status.account_id = oauth.account_id;
                }
                AuthCredential::SignedOut(account) => {
                    status.kind = "oauth".into();
                    status.email = account.email;
                    status.oauth_type = Some(account.oauth_type);
                    status.account_id = account.account_id;
                }
                AuthCredential::Api { .. } => {}
            }
            out.push(status);
        }
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::app::auth::{load_credential_in, save_credential_in, save_token_in};
    use hya_provider::ExposeSecret as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_oauth_bearer() {
        use std::time::Instant;
        let flow = FakeFlow::new("chatgpt-plan");
        for entries in [1, 32] {
            let dir = tempfile::tempdir().unwrap();
            for i in 0..entries - 1 {
                save_token_in(dir.path(), &format!("provider-{i}"), &"x".repeat(512)).unwrap();
            }
            let credential = OAuthCredential {
                oauth_type: "chatgpt-plan".into(),
                client_id: None,
                access_token: "x".repeat(512),
                refresh_token: "r".repeat(128),
                expires_at: (time::OffsetDateTime::now_utc() + time::Duration::hours(2))
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap(),
                account_id: Some("benchmark-account".into()),
                id_token: None,
            };
            save_credential_in(dir.path(), "codex", &AuthCredential::OAuth(credential)).unwrap();
            let file_bytes = std::fs::metadata(dir.path().join("auth.json"))
                .unwrap()
                .len();
            let cache = cached_auth(dir.path());
            for sample in 0..5 {
                let t = Instant::now();
                for _ in 0..1000 {
                    let token = ensure_access_token_cached(&cache, "codex", &flow)
                        .await
                        .unwrap();
                    assert_eq!(token.expose_secret().len(), 512);
                }
                let us = t.elapsed().as_secs_f64() * 1e3;
                assert_eq!(flow.refresh_calls.load(Ordering::Relaxed), 0);
                println!(
                    "oauth sample={sample} entries={entries} file_bytes={file_bytes} us={us:.3}"
                );
            }
        }
    }

    /// A flow whose refresh rotates the tokens without any network.
    struct FakeFlow {
        oauth_type: &'static str,
        refresh_calls: Arc<AtomicUsize>,
        pause: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    impl FakeFlow {
        fn new(oauth_type: &'static str) -> Self {
            Self {
                oauth_type,
                refresh_calls: Arc::new(AtomicUsize::new(0)),
                pause: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl ProviderAuthFlow for FakeFlow {
        fn oauth_type(&self) -> &str {
            self.oauth_type
        }
        fn default_base_url(&self) -> &str {
            "http://127.0.0.1:9/v1"
        }
        fn default_model(&self) -> &str {
            "m"
        }
        async fn login(
            &self,
            _request: hya_provider::OAuthLoginRequest,
            _http: Arc<dyn OAuthHttpClient>,
        ) -> Result<OAuthCredential, OAuthError> {
            Err(OAuthError::Protocol("no login in tests".into()))
        }
        async fn refresh(
            &self,
            credential: &OAuthCredential,
            _http: Arc<dyn OAuthHttpClient>,
        ) -> Result<OAuthCredential, OAuthError> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, resume)) = &self.pause {
                entered.notify_one();
                resume.notified().await;
            }
            Ok(OAuthCredential {
                oauth_type: credential.oauth_type.clone(),
                client_id: None,
                access_token: format!(
                    "{}-refreshed-by-{}",
                    credential.access_token, self.oauth_type
                ),
                refresh_token: format!("{}-next", credential.refresh_token),
                expires_at: "2099-01-01T00:00:00Z".into(),
                account_id: None,
                id_token: None,
            })
        }
    }

    struct SlowFlow;

    #[async_trait::async_trait]
    impl ProviderAuthFlow for SlowFlow {
        fn oauth_type(&self) -> &str {
            "chatgpt-plan"
        }
        fn default_base_url(&self) -> &str {
            "http://127.0.0.1:9/v1"
        }
        fn default_model(&self) -> &str {
            "m"
        }
        async fn login(
            &self,
            _request: hya_provider::OAuthLoginRequest,
            _http: Arc<dyn OAuthHttpClient>,
        ) -> Result<OAuthCredential, OAuthError> {
            Err(OAuthError::Protocol("no login".into()))
        }
        async fn refresh(
            &self,
            _credential: &OAuthCredential,
            _http: Arc<dyn OAuthHttpClient>,
        ) -> Result<OAuthCredential, OAuthError> {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Err(OAuthError::Timeout("unreachable".into()))
        }
    }

    fn tempdir() -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hya-oauth-ensure-{}-{}-{}",
            nanos,
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn api_token_returns_without_refresh() {
        let dir = tempdir();
        save_token_in(&dir, "anthropic", "sk-test").unwrap();
        let token = ensure_access_token_in(&dir, "anthropic", &FakeFlow::new("chatgpt-plan"))
            .await
            .unwrap();
        assert_eq!(token.expose_secret(), "sk-test");
    }

    #[tokio::test]
    async fn fresh_oauth_token_returned_as_is() {
        let dir = tempdir();
        let far = time::OffsetDateTime::now_utc() + time::Duration::hours(2);
        let expires = far
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        save_credential_in(
            &dir,
            "codex",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "chatgpt-plan".into(),
                client_id: None,
                access_token: "fresh-access".into(),
                refresh_token: "rt".into(),
                expires_at: expires,
                account_id: Some("a1".into()),
                id_token: None,
            }),
        )
        .unwrap();
        let token = ensure_access_token_in(&dir, "codex", &FakeFlow::new("chatgpt-plan"))
            .await
            .unwrap();
        assert_eq!(token.expose_secret(), "fresh-access");
    }

    #[test]
    fn status_lists_api_and_oauth() {
        let dir = tempdir();
        save_token_in(&dir, "anthropic", "sk").unwrap();
        let far = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
        let expires = far
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        save_credential_in(
            &dir,
            "grok",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "grok-build".into(),
                client_id: None,
                access_token: "a".into(),
                refresh_token: "r".into(),
                expires_at: expires.clone(),
                account_id: None,
                id_token: Some("e30.eyJlbWFpbCI6Im1lQGV4YW1wbGUuY29tIn0.sig".into()),
            }),
        )
        .unwrap();
        let statuses = oauth_status_in(&dir, None).unwrap();
        assert_eq!(statuses.len(), 2);
        let grok = statuses.iter().find(|s| s.provider == "grok").unwrap();
        assert_eq!(grok.kind, "oauth");
        assert_eq!(grok.oauth_type.as_deref(), Some("grok-build"));
        assert_eq!(grok.email.as_deref(), Some("me@example.com"));
        assert!(!grok.expired);
    }

    #[tokio::test]
    async fn switching_provider_from_codex_to_grok_refuses_cross_issuer_refresh() {
        let dir = tempdir();
        let expired = "2020-01-01T00:00:00Z".to_string();
        let fresh = (time::OffsetDateTime::now_utc() + time::Duration::hours(2))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();

        // Live route was constructed for `chatgpt-plan`.
        let codex_flow = FakeFlow::new("chatgpt-plan");

        // Case 1: The stored credential is switched to an expired `grok-build` credential.
        save_credential_in(
            &dir,
            "shared",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "grok-build".into(),
                client_id: None,
                access_token: "grok-access".into(),
                refresh_token: "grok-secret-refresh".into(),
                expires_at: expired.clone(),
                account_id: None,
                id_token: None,
            }),
        )
        .unwrap();
        let err = ensure_access_token_in(&dir, "shared", &codex_flow)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                OAuthError::TypeMismatch {
                    ref provider,
                    ref expected,
                    ref actual,
                } if provider == "shared" && expected == "chatgpt-plan" && actual == "grok-build"
            ),
            "{err:?}"
        );
        assert_eq!(
            codex_flow.refresh_calls.load(Ordering::SeqCst),
            0,
            "OpenAI Codex flow must never receive a Grok refresh token"
        );

        // Case 2: Forced refresh after 401 also refuses cross-issuer refresh.
        let err = force_refresh_access_token_in(&dir, "shared", "grok-access", &codex_flow)
            .await
            .unwrap_err();
        assert!(matches!(err, OAuthError::TypeMismatch { .. }), "{err:?}");
        assert_eq!(codex_flow.refresh_calls.load(Ordering::SeqCst), 0);

        // Case 3: Even a fresh `grok-build` access token is refused on the stale `chatgpt-plan` route.
        save_credential_in(
            &dir,
            "shared",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "grok-build".into(),
                client_id: None,
                access_token: "grok-fresh-access".into(),
                refresh_token: "grok-secret-refresh".into(),
                expires_at: fresh,
                account_id: None,
                id_token: None,
            }),
        )
        .unwrap();
        let err = ensure_access_token_in(&dir, "shared", &codex_flow)
            .await
            .unwrap_err();
        assert!(matches!(err, OAuthError::TypeMismatch { .. }), "{err:?}");
        assert_eq!(codex_flow.refresh_calls.load(Ordering::SeqCst), 0);

        // Case 4: Credential changes from `chatgpt-plan` to `grok-build` *while waiting*
        // on the single-flight refresh lock (post-lock re-read catches it).
        save_credential_in(
            &dir,
            "shared",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "chatgpt-plan".into(),
                client_id: None,
                access_token: "codex-stale".into(),
                refresh_token: "codex-rt".into(),
                expires_at: expired.clone(),
                account_id: Some("acct-1".into()),
                id_token: None,
            }),
        )
        .unwrap();
        let cache = cached_auth(&dir);
        let pending = cache.refresh_lock("shared");
        let guard = pending.lock().await;
        let waiter_dir = dir.clone();
        let waiter = tokio::spawn(async move {
            let flow = FakeFlow::new("chatgpt-plan");
            let calls = Arc::clone(&flow.refresh_calls);
            let res = ensure_access_token_in(&waiter_dir, "shared", &flow).await;
            (res, calls.load(Ordering::SeqCst))
        });
        // Give the waiter task time to read the pre-lock Codex credential and park on refresh_lock.
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Replace the shared provider credential with a Grok credential before releasing the lock.
        save_credential_in(
            &dir,
            "shared",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "grok-build".into(),
                client_id: None,
                access_token: "grok-after-lock".into(),
                refresh_token: "grok-rt-after-lock".into(),
                expires_at: expired,
                account_id: None,
                id_token: None,
            }),
        )
        .unwrap();
        drop(guard);
        let (res, calls) = waiter.await.unwrap();
        assert!(
            matches!(res, Err(OAuthError::TypeMismatch { .. })),
            "expected TypeMismatch after post-lock swap, got {res:?}"
        );
        assert_eq!(calls, 0, "must not call codex flow after post-lock swap");
    }

    #[tokio::test]
    async fn expiry_coalesces_per_provider_and_other_providers_can_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for provider in ["a", "b"] {
            save_credential_in(
                dir,
                provider,
                &AuthCredential::OAuth(OAuthCredential {
                    oauth_type: "flow".into(),
                    client_id: None,
                    access_token: provider.into(),
                    refresh_token: "refresh".into(),
                    expires_at: "2020-01-01T00:00:00Z".into(),
                    account_id: None,
                    id_token: None,
                }),
            )
            .unwrap();
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let mut a = FakeFlow::new("flow");
        a.pause = Some((entered.clone(), resume.clone()));
        let b = FakeFlow::new("flow");
        let first_a = ensure_access_token_in(dir, "a", &a);
        let second_a = ensure_access_token_in(dir, "a", &a);
        let b_while_a_is_pending = async {
            entered.notified().await;
            let token = ensure_access_token_in(dir, "b", &b).await.unwrap();
            assert_eq!(token.expose_secret(), "b-refreshed-by-flow");
            resume.notify_one();
        };
        let (first, second, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(first_a, second_a, b_while_a_is_pending)
        })
        .await
        .expect("provider b must finish before we release provider a");
        assert_eq!(first.unwrap().expose_secret(), "a-refreshed-by-flow");
        assert_eq!(second.unwrap().expose_secret(), "a-refreshed-by-flow");
        assert_eq!(a.refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(b.refresh_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bearer_cache_uses_no_io_until_external_atomic_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let replacement = tempfile::tempdir_in(dir.path()).unwrap();
        let flow = FakeFlow::new("flow");
        let cache = cached_auth(dir.path());
        save_token_in(dir.path(), "api", "first").unwrap();
        assert_eq!(
            ensure_access_token_cached(&cache, "api", &flow)
                .await
                .unwrap()
                .expose_secret(),
            "first"
        );
        let before = cache.slow_paths();
        for _ in 0..32 {
            assert_eq!(
                ensure_access_token_cached(&cache, "api", &flow)
                    .await
                    .unwrap()
                    .expose_secret(),
                "first"
            );
        }
        if cache.is_watched() {
            assert_eq!(
                cache.slow_paths(),
                before,
                "steady state skips the reload mutex, stat and read"
            );
        }

        save_token_in(replacement.path(), "api", "second").unwrap();
        std::fs::rename(
            crate::app::auth::auth_file_in(replacement.path()),
            crate::app::auth::auth_file_in(dir.path()),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let token = ensure_access_token_cached(&cache, "api", &flow)
                    .await
                    .unwrap();
                if token.expose_secret() == "second" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("external atomic rename did not invalidate the credential");
        let released = Arc::downgrade(&cache);
        drop(cache);
        assert!(
            released.upgrade().is_none(),
            "the global index must not own the cache"
        );
    }

    #[tokio::test]
    async fn dropping_in_flight_refresh_future_cancels_immediately() {
        let dir = tempdir();
        save_credential_in(
            &dir,
            "codex",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "chatgpt-plan".into(),
                client_id: None,
                access_token: "stale".into(),
                refresh_token: "rt".into(),
                expires_at: "2020-01-01T00:00:00Z".into(),
                account_id: None,
                id_token: None,
            }),
        )
        .unwrap();
        let started = tokio::time::Instant::now();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(25),
            ensure_access_token_in(&dir, "codex", &SlowFlow),
        )
        .await;
        assert!(cancelled.is_err(), "outer timeout should cancel refresh");
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn concurrent_forced_refreshes_perform_one_network_refresh() {
        let dir = tempdir();
        let expires = (time::OffsetDateTime::now_utc() - time::Duration::hours(1))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        save_credential_in(
            &dir,
            "codex",
            &AuthCredential::OAuth(OAuthCredential {
                oauth_type: "chatgpt-plan".into(),
                client_id: None,
                access_token: "stale-t0".into(),
                refresh_token: "rt-0".into(),
                expires_at: expires,
                account_id: Some("acct-1".into()),
                id_token: None,
            }),
        )
        .unwrap();

        // Eight streams all rejected with 401 against "stale-t0" force a
        // refresh simultaneously: exactly one network refresh may happen and
        // every caller must leave with the same rotated access token.
        let writer_dir = dir.clone();
        let writer = tokio::task::spawn_blocking(move || {
            for index in 0..24 {
                save_token_in(&writer_dir, &format!("api-{index}"), "sk-test").unwrap();
            }
        });
        let network_calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let task_dir = dir.clone();
            let task_calls = Arc::clone(&network_calls);
            handles.push(tokio::spawn(async move {
                force_refresh_with(
                    &task_dir,
                    "codex",
                    "stale-t0",
                    "chatgpt-plan",
                    move |latest| {
                        let calls = Arc::clone(&task_calls);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            // Widen the contention window so slower followers must
                            // queue behind the refresh instead of racing past it.
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            Ok::<_, OAuthError>(OAuthCredential {
                                oauth_type: latest.oauth_type,
                                client_id: None,
                                access_token: format!("rotated-{}", latest.access_token),
                                refresh_token: format!("rt-next-{}", latest.refresh_token),
                                expires_at: (time::OffsetDateTime::now_utc()
                                    + time::Duration::hours(2))
                                .format(&time::format_description::well_known::Rfc3339)
                                .unwrap(),
                                account_id: latest.account_id.clone(),
                                id_token: latest.id_token.clone(),
                            })
                        }
                    },
                )
                .await
                .expect("forced refresh should succeed for every waiter")
            }));
        }
        let mut tokens = Vec::new();
        for handle in handles {
            tokens.push(handle.await.expect("task join"));
        }

        assert!(
            tokens
                .iter()
                .all(|token| token.expose_secret() == "rotated-stale-t0")
        );
        writer.await.unwrap();
        assert_eq!(crate::app::auth::list_tokens_in(&dir).unwrap().len(), 25);
        assert_eq!(network_calls.load(Ordering::SeqCst), 1);
        match load_credential_in(&dir, "codex").unwrap() {
            Some(AuthCredential::OAuth(stored)) => {
                assert_eq!(stored.access_token, "rotated-stale-t0")
            }
            other => panic!("expected stored oauth credential, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stored_json_credentials_load_and_refresh_through_registered_flow() {
        let dir = tempdir();
        std::fs::write(
            crate::app::auth::auth_file_in(&dir),
            br#"{
                "api": {"type":"api","token":"sk-051"},
                "codex": {"type":"oauth","oauth_type":"chatgpt-plan","access_token":"codex-access",
                          "refresh_token":"codex-refresh","expires_at":"2020-01-01T00:00:00Z",
                          "account_id":"acct-051","id_token":"id.jwt"},
                "grok": {"type":"oauth","oauth_type":"grok-build","access_token":"grok-access",
                         "refresh_token":"grok-refresh","expires_at":"2020-01-01T00:00:00Z"}
            }"#,
        )
        .unwrap();
        assert_eq!(
            ensure_access_token_in(&dir, "api", &FakeFlow::new("chatgpt-plan"))
                .await
                .unwrap()
                .expose_secret(),
            "sk-051"
        );

        // A refresh dispatches to the flow registered under the credential's
        // type (the bundles' `registers_kind_*` tests pin that they register
        // these two types).
        let mut kinds = crate::app::provider_kinds::ProviderKinds::core();
        for oauth_type in ["chatgpt-plan", "grok-build"] {
            let flow: Arc<dyn ProviderAuthFlow> = Arc::new(FakeFlow::new(oauth_type));
            kinds
                .register(
                    "test",
                    hya_provider::ProviderKindEntry {
                        protocol: hya_provider_test_support::stub_protocol(oauth_type),
                        auth_flow: Some(flow),
                    },
                )
                .unwrap();
        }
        for (id, access) in [("codex", "codex-access"), ("grok", "grok-access")] {
            let Some(AuthCredential::OAuth(stored)) = load_credential_in(&dir, id).unwrap() else {
                panic!("{id} is not an OAuth credential");
            };
            let flow = kinds.auth_flow(&stored.oauth_type).unwrap();
            let token = ensure_access_token_in(&dir, id, flow.as_ref())
                .await
                .unwrap();
            assert_eq!(
                token.expose_secret().as_str(),
                format!("{access}-refreshed-by-{}", stored.oauth_type)
            );
            let Some(AuthCredential::OAuth(saved)) = load_credential_in(&dir, id).unwrap() else {
                panic!("{id} lost its OAuth credential");
            };
            assert_eq!(saved.access_token.as_str(), token.expose_secret().as_str());
            // A refresh that omits account claims keeps the stored account.
            assert_eq!(saved.account_id, stored.account_id);
        }
    }
}
