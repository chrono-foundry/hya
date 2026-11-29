//! OAuth helpers shared by the Codex and Grok login flows.

use std::time::Duration;

use hya_provider::OAuthError;

/// Format an RFC3339 UTC expiry from `expires_in` seconds.
///
/// # Errors
/// [`OAuthError::Protocol`] for a non-positive `expires_in`.
pub fn expires_at_from_secs(expires_in: i64) -> Result<String, OAuthError> {
    if expires_in <= 0 {
        return Err(OAuthError::Protocol(
            "token response missing or non-positive expires_in".into(),
        ));
    }
    let now = time::OffsetDateTime::now_utc();
    let expires = now + time::Duration::seconds(expires_in);
    expires
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| OAuthError::Protocol(e.to_string()))
}

/// Decode a JWT payload without verifying the signature (claim extraction only).
#[must_use]
pub fn decode_jwt_claims(token: &str) -> serde_json::Value {
    let mut parts = token.split('.');
    let (_hdr, payload, _sig) = match (parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(p), Some(s)) if !h.is_empty() && !p.is_empty() && !s.is_empty() => (h, p, s),
        _ => return serde_json::Value::Null,
    };
    use base64::Engine as _;
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) else {
        // Some JWTs include padding.
        let Ok(bytes) = base64::engine::general_purpose::URL_SAFE.decode(payload) else {
            return serde_json::Value::Null;
        };
        return serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    };
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

/// Derive RFC3339 expiry from a JWT `exp` claim.
///
/// # Errors
/// [`OAuthError::Protocol`] when the token has no valid `exp` claim.
pub fn expires_at_from_jwt(access_token: &str) -> Result<String, OAuthError> {
    let claims = decode_jwt_claims(access_token);
    let exp = claims
        .get("exp")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| OAuthError::Protocol("access token JWT missing exp claim".into()))?;
    let expires = time::OffsetDateTime::from_unix_timestamp(exp)
        .map_err(|e| OAuthError::Protocol(e.to_string()))?;
    expires
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| OAuthError::Protocol(e.to_string()))
}

/// Best-effort open URL in a system browser.
pub fn open_browser(url: &str) {
    let cmds: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["open", url]]
    } else if cfg!(target_os = "windows") {
        &[&["cmd", "/C", "start", "", url]]
    } else {
        &[&["xdg-open", url], &["gio", "open", url]]
    };
    for cmd in cmds {
        if std::process::Command::new(cmd[0])
            .args(&cmd[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

/// Shared form POST helper for OAuth endpoints.
pub async fn post_form(
    client: &reqwest::Client,
    url: &str,
    form: &[(&str, &str)],
) -> Result<serde_json::Value, OAuthError> {
    let resp = client
        .post(url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(form)
        .send()
        .await
        .map_err(|e| OAuthError::Network(e.to_string()))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| OAuthError::Network(e.to_string()))?;
    let json: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|_| serde_json::json!({ "error": "non_json", "error_description": body }));
    if status.is_success() {
        return Ok(json);
    }
    let error = json
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown_error");
    let description = json
        .get("error_description")
        .and_then(|v| v.as_str())
        .unwrap_or(body.as_str());
    Err(OAuthError::Protocol(format!(
        "{url} returned {status}: {error}: {description}"
    )))
}

/// Extract string field from JSON object.
#[must_use]
pub fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

/// HTTP client of the OAuth endpoints: 30 s timeout, no redirects.
///
/// # Errors
/// [`OAuthError::Network`] when the client cannot be built.
pub fn http_client() -> Result<reqwest::Client, OAuthError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| OAuthError::Network(e.to_string()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn jwt_exp_to_expires_at() {
        // header.payload.sig — payload is {"exp":1893456000} (2030-01-01)
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"exp":1893456000,"sub":"u"}"#);
        let jwt = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        let expires = expires_at_from_jwt(&jwt).unwrap();
        assert!(expires.starts_with("2030-01-01"));
    }
}
