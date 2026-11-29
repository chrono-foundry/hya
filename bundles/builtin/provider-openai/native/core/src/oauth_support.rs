//! OAuth helpers shared by the Codex and Grok login flows.

use hya_provider::{OAuthError, OAuthHttpClient};

/// Maximum characters preserved from an upstream OAuth JSON error description.
pub const MAX_OAUTH_ERROR_DETAIL_CHARS: usize = 160;

/// Maximum characters preserved for a structured OAuth error code.
const MAX_OAUTH_ERROR_CODE_CHARS: usize = 64;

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

/// Sanitize a structured OAuth error code (`invalid_grant`, `access_denied`, …).
///
/// Non-code strings (whitespace, control chars, markup, overlong text) collapse
/// to `"unknown_error"` so arbitrary upstream payloads cannot masquerade as
/// structured codes.
#[must_use]
pub fn sanitize_error_code(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_OAUTH_ERROR_CODE_CHARS
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return "unknown_error".to_string();
    }
    trimmed.to_string()
}

/// Normalize and bound an upstream OAuth error description: strips control
/// characters, collapses whitespace, and caps length at
/// [`MAX_OAUTH_ERROR_DETAIL_CHARS`].
#[must_use]
pub fn sanitize_error_detail(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= MAX_OAUTH_ERROR_DETAIL_CHARS {
            truncated = true;
            break;
        }
        out.push(mapped);
        count += 1;
    }
    let trimmed = out.trim_end();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_string()
    }
}

/// Format a bounded, sanitized upstream OAuth HTTP error without reflecting raw
/// non-JSON response bodies verbatim.
#[must_use]
pub fn format_upstream_error(status: u16, body: &str) -> String {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return format!("HTTP {status}: non_json_response");
    };
    let code = json
        .pointer("/error/code")
        .and_then(|v| v.as_str())
        .or_else(|| json_str(&json, "error"))
        .map(sanitize_error_code)
        .unwrap_or_else(|| "unknown_error".to_string());
    let detail = json
        .pointer("/error/message")
        .and_then(|v| v.as_str())
        .or_else(|| json_str(&json, "error_description"))
        .map(sanitize_error_detail)
        .filter(|s| !s.is_empty());
    match detail {
        Some(detail) => format!("HTTP {status}: {code}: {detail}"),
        None => format!("HTTP {status}: {code}"),
    }
}

/// Shared form POST helper for OAuth endpoints over the host [`OAuthHttpClient`].
pub async fn post_form(
    client: &dyn OAuthHttpClient,
    url: &str,
    form: &[(&str, &str)],
) -> Result<serde_json::Value, OAuthError> {
    let owned_form: Vec<(String, String)> = form
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let resp = client.post_form(url, &owned_form).await?;
    if (200..300).contains(&resp.status) {
        return serde_json::from_str(&resp.body).map_err(|_| {
            OAuthError::Protocol(format!(
                "{url} returned HTTP {}: non_json_response",
                resp.status
            ))
        });
    }
    Err(OAuthError::Protocol(format!(
        "{url} returned {}",
        format_upstream_error(resp.status, &resp.body)
    )))
}

/// Shared JSON POST helper for OAuth endpoints over the host [`OAuthHttpClient`].
pub async fn post_json(
    client: &dyn OAuthHttpClient,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, OAuthError> {
    let resp = client.post_json(url, body).await?;
    if (200..300).contains(&resp.status) {
        return serde_json::from_str(&resp.body).map_err(|_| {
            OAuthError::Protocol(format!(
                "{url} returned HTTP {}: non_json_response",
                resp.status
            ))
        });
    }
    Err(OAuthError::Protocol(format!(
        "{url} returned {}",
        format_upstream_error(resp.status, &resp.body)
    )))
}

/// Extract string field from JSON object.
#[must_use]
pub fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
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

    #[test]
    fn upstream_error_never_reflects_raw_non_json_and_bounds_descriptions() {
        let raw_html = "<html><body>Set-Cookie: session=super-secret-value</body></html>";
        let formatted = format_upstream_error(502, raw_html);
        assert_eq!(formatted, "HTTP 502: non_json_response");
        assert!(!formatted.contains("super-secret-value"));

        let huge_desc = format!("line1\n\x1b[31mline2 {}", "x".repeat(500));
        let json_body = serde_json::json!({
            "error": "invalid_grant",
            "error_description": huge_desc,
        })
        .to_string();
        let formatted = format_upstream_error(400, &json_body);
        assert!(
            formatted.starts_with("HTTP 400: invalid_grant: line1"),
            "{formatted}"
        );
        assert!(formatted.ends_with("..."), "{formatted}");
        assert!(!formatted.contains('\n'), "{formatted}");
        assert!(!formatted.contains('\x1b'), "{formatted}");
        assert!(formatted.len() < 220, "len={}", formatted.len());

        let bad_code = serde_json::json!({
            "error": "not a code <script>alert(1)</script>"
        })
        .to_string();
        assert_eq!(
            format_upstream_error(400, &bad_code),
            "HTTP 400: unknown_error"
        );
    }
}
