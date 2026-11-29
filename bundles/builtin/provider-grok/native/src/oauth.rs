//! xAI Grok Build / SuperGrok OAuth via RFC 8628 device code.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hya_provider::{
    OAuthCredential, OAuthError, OAuthHttpClient, OAuthLoginRequest, ProviderAuthFlow,
};
use hya_provider_openai_core::oauth_support::{
    expires_at_from_jwt, expires_at_from_secs, format_upstream_error, json_str, open_browser,
    post_form, sanitize_error_code, sanitize_error_detail,
};

/// OAuth type id of the Grok Build CLI flow.
const OAUTH_TYPE: &str = "grok-build";

/// Grok Build / xAI CLI login and refresh (`--type grok-build`).
pub struct GrokAuthFlow;

#[async_trait]
impl ProviderAuthFlow for GrokAuthFlow {
    fn oauth_type(&self) -> &str {
        OAUTH_TYPE
    }

    fn default_base_url(&self) -> &str {
        "https://cli-chat-proxy.grok.com/v1"
    }

    fn default_model(&self) -> &str {
        "grok-4.5"
    }

    /// Device code; opens the browser unless `--no-browser`.
    async fn login(
        &self,
        request: OAuthLoginRequest,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError> {
        login_grok_build(
            http.as_ref(),
            request.timeout,
            request.browser.unwrap_or(true),
        )
        .await
    }

    async fn refresh(
        &self,
        credential: &OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError> {
        if credential.oauth_type != OAUTH_TYPE {
            return Err(OAuthError::TypeMismatch {
                provider: "?".into(),
                expected: OAUTH_TYPE.into(),
                actual: credential.oauth_type.clone(),
            });
        }
        refresh_grok_build(http.as_ref(), &credential.refresh_token).await
    }
}

const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access conversations:read conversations:write";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Interactive device-code login for grok-build.
async fn login_grok_build(
    http: &dyn OAuthHttpClient,
    timeout: Duration,
    open: bool,
) -> Result<OAuthCredential, OAuthError> {
    let start = post_form(
        http,
        DEVICE_CODE_URL,
        &[("client_id", CLIENT_ID), ("scope", SCOPE)],
    )
    .await?;

    let device_code = json_str(&start, "device_code")
        .ok_or_else(|| OAuthError::Protocol("device-code response missing device_code".into()))?
        .to_string();
    let user_code = json_str(&start, "user_code").unwrap_or("").to_string();
    let verification = json_str(&start, "verification_uri_complete")
        .or_else(|| json_str(&start, "verification_uri"))
        .unwrap_or("https://accounts.x.ai/device")
        .to_string();
    let interval = start
        .get("interval")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .max(1);
    let mut poll_interval = Duration::from_secs(interval);
    let expires_in = start
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(timeout.as_secs());
    let device_deadline =
        tokio::time::Instant::now() + Duration::from_secs(expires_in).min(timeout);
    let overall_deadline = tokio::time::Instant::now() + timeout;

    println!("\nxAI Grok Build sign-in (device code):");
    println!("  Open: {verification}");
    if !user_code.is_empty() {
        println!("  Code: {user_code}");
    }
    println!("Waiting for authorization...\n");
    if open {
        open_browser(&verification);
    }

    loop {
        let now = tokio::time::Instant::now();
        if now >= overall_deadline || now >= device_deadline {
            return Err(OAuthError::Timeout(
                "timed out waiting for xAI device authorization".into(),
            ));
        }

        let poll = http
            .post_form(
                TOKEN_URL,
                &[
                    ("grant_type".into(), DEVICE_GRANT.into()),
                    ("client_id".into(), CLIENT_ID.into()),
                    ("device_code".into(), device_code.clone()),
                ],
            )
            .await?;
        let status = poll.status;
        let json: serde_json::Value =
            serde_json::from_str(&poll.body).unwrap_or_else(|_| serde_json::json!({}));

        if (200..300).contains(&status) && json_str(&json, "access_token").is_some() {
            return credential_from_token_response(&json, None);
        }

        let error = json_str(&json, "error").unwrap_or("");
        match error {
            "authorization_pending" => {
                tokio::time::sleep(poll_interval).await;
            }
            "slow_down" => {
                poll_interval =
                    (poll_interval + Duration::from_secs(5)).min(Duration::from_secs(30));
                tokio::time::sleep(poll_interval).await;
            }
            "access_denied" | "authorization_denied" | "expired_token" => {
                return Err(OAuthError::Protocol(format!(
                    "device authorization failed: {}",
                    sanitize_error_code(error)
                )));
            }
            "" if !(200..300).contains(&status) => {
                return Err(OAuthError::Protocol(format!(
                    "device token endpoint returned {}",
                    format_upstream_error(status, &poll.body)
                )));
            }
            other if !other.is_empty() => {
                return Err(OAuthError::Protocol(format!(
                    "device authorization failed: {}",
                    sanitize_error_code(other)
                )));
            }
            _ => tokio::time::sleep(poll_interval).await,
        }
    }
}

/// Refresh a grok-build access token (refresh tokens rotate).
async fn refresh_grok_build(
    http: &dyn OAuthHttpClient,
    refresh_token: &str,
) -> Result<OAuthCredential, OAuthError> {
    let resp = http
        .post_form(
            TOKEN_URL,
            &[
                ("grant_type".into(), "refresh_token".into()),
                ("client_id".into(), CLIENT_ID.into()),
                ("refresh_token".into(), refresh_token.into()),
            ],
        )
        .await?;
    let status = resp.status;
    let json: serde_json::Value =
        serde_json::from_str(&resp.body).unwrap_or_else(|_| serde_json::json!({}));

    if status == 403 {
        let detail = json_str(&json, "error_description")
            .map(sanitize_error_detail)
            .filter(|s| !s.is_empty())
            .or_else(|| json_str(&json, "error").map(sanitize_error_code))
            .unwrap_or_else(|| "forbidden".to_string());
        return Err(OAuthError::Entitlement {
            provider: "?".into(),
            detail,
        });
    }
    if status == 400 || status == 401 {
        let err = json_str(&json, "error")
            .map(sanitize_error_code)
            .unwrap_or_else(|| "invalid_grant".to_string());
        return Err(OAuthError::needs_login(
            "?",
            OAUTH_TYPE,
            format!("refresh failed: {err}"),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(OAuthError::Protocol(format!(
            "refresh failed ({})",
            format_upstream_error(status, &resp.body)
        )));
    }
    // xAI rotates refresh tokens — require a new one when present; fall back only
    // if the server reuses the old token without rotation.
    let new_refresh = json_str(&json, "refresh_token").unwrap_or(refresh_token);
    if new_refresh.is_empty() {
        return Err(OAuthError::Protocol(
            "refresh response missing refresh_token after rotation".into(),
        ));
    }
    credential_from_token_response(&json, Some(new_refresh))
}

fn credential_from_token_response(
    payload: &serde_json::Value,
    fallback_refresh: Option<&str>,
) -> Result<OAuthCredential, OAuthError> {
    let access_token = json_str(payload, "access_token")
        .ok_or_else(|| OAuthError::Protocol("token response missing access_token".into()))?
        .to_string();
    let refresh_token = json_str(payload, "refresh_token")
        .or(fallback_refresh)
        .ok_or_else(|| OAuthError::Protocol("token response missing refresh_token".into()))?
        .to_string();
    if refresh_token.is_empty() {
        return Err(OAuthError::Protocol(
            "token response missing refresh_token".into(),
        ));
    }
    let expires_at = if let Some(exp_in) = payload.get("expires_in").and_then(|v| v.as_i64()) {
        expires_at_from_secs(exp_in)?
    } else {
        expires_at_from_jwt(&access_token)?
    };
    let id_token = json_str(payload, "id_token").map(str::to_string);
    Ok(OAuthCredential {
        oauth_type: OAUTH_TYPE.to_string(),
        access_token,
        refresh_token,
        expires_at,
        account_id: None,
        id_token,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn parses_token_with_jwt_exp_when_expires_in_missing() {
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":1893456000}"#);
        let access = format!("h.{payload}.s");
        let resp = serde_json::json!({
            "access_token": access,
            "refresh_token": "rt-1"
        });
        let cred = credential_from_token_response(&resp, None).unwrap();
        assert_eq!(cred.refresh_token, "rt-1");
        assert!(cred.expires_at.starts_with("2030-01-01"));
        assert_eq!(cred.oauth_type, OAUTH_TYPE);
    }

    #[test]
    fn requires_refresh_token() {
        let resp = serde_json::json!({
            "access_token": "a",
            "expires_in": 60
        });
        assert!(credential_from_token_response(&resp, None).is_err());
    }

    struct MockOAuthHttp {
        calls: std::sync::atomic::AtomicUsize,
        status: u16,
        body: String,
    }

    #[async_trait]
    impl OAuthHttpClient for MockOAuthHttp {
        async fn post_form(
            &self,
            _url: &str,
            _form: &[(String, String)],
        ) -> Result<hya_provider::OAuthHttpResponse, OAuthError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(hya_provider::OAuthHttpResponse {
                status: self.status,
                body: self.body.clone(),
            })
        }

        async fn post_json(
            &self,
            _url: &str,
            _body: &serde_json::Value,
        ) -> Result<hya_provider::OAuthHttpResponse, OAuthError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(hya_provider::OAuthHttpResponse {
                status: self.status,
                body: self.body.clone(),
            })
        }
    }

    #[tokio::test]
    async fn grok_refresh_refuses_mismatched_oauth_type_without_network_call() {
        let http = Arc::new(MockOAuthHttp {
            calls: std::sync::atomic::AtomicUsize::new(0),
            status: 200,
            body: "{}".into(),
        });
        let codex_cred = OAuthCredential {
            oauth_type: "openai-codex".into(),
            access_token: "codex-access".into(),
            refresh_token: "codex-secret-refresh".into(),
            expires_at: "2020-01-01T00:00:00Z".into(),
            account_id: Some("acct-1".into()),
            id_token: None,
        };
        let err = GrokAuthFlow
            .refresh(&codex_cred, Arc::clone(&http) as Arc<dyn OAuthHttpClient>)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                OAuthError::TypeMismatch {
                    ref expected,
                    ref actual,
                    ..
                } if expected == "grok-build" && actual == "openai-codex"
            ),
            "{err:?}"
        );
        assert_eq!(http.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn grok_refresh_bounds_and_sanitizes_upstream_errors() {
        let cred = OAuthCredential {
            oauth_type: OAUTH_TYPE.into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: "2020-01-01T00:00:00Z".into(),
            account_id: None,
            id_token: None,
        };
        // Non-JSON 500 never reflects raw upstream body.
        let http_500 = Arc::new(MockOAuthHttp {
            calls: std::sync::atomic::AtomicUsize::new(0),
            status: 500,
            body: "<html>secret-cookie-leak</html>".into(),
        });
        let err = GrokAuthFlow
            .refresh(&cred, http_500 as Arc<dyn OAuthHttpClient>)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("non_json_response"), "{msg}");
        assert!(!msg.contains("secret-cookie-leak"), "{msg}");

        // Non-JSON 403 maps to structured "forbidden" rather than reflecting raw body.
        let http_403 = Arc::new(MockOAuthHttp {
            calls: std::sync::atomic::AtomicUsize::new(0),
            status: 403,
            body: "raw-entitlement-dump-secret".into(),
        });
        let err = GrokAuthFlow
            .refresh(&cred, http_403 as Arc<dyn OAuthHttpClient>)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("forbidden"), "{msg}");
        assert!(!msg.contains("raw-entitlement-dump-secret"), "{msg}");
    }
}
