//! Loopback HTTP callback server for authorization-code OAuth (RFC 8252).
//!
//! Uses async `tokio::net::TcpListener` so dropping/cancelling the login future
//! immediately aborts the wait and releases the loopback port without leaking a
//! blocking thread.

use std::collections::HashMap;
use std::time::Duration;

use hya_provider::OAuthError;
use hya_provider_openai_core::oauth_support::{sanitize_error_code, sanitize_error_detail};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// Bind the loopback callback listener on `127.0.0.1:<port>`.
pub(super) async fn bind_callback(port: u16) -> Result<TcpListener, OAuthError> {
    TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| OAuthError::Protocol(format!("bind OAuth callback on 127.0.0.1:{port}: {e}")))
}

/// Wait asynchronously for a single OAuth redirect on `listener` matching
/// `path`. Returns query parameters (`code`, `state`, `error`, …) and is
/// immediately abortable when the returned future is dropped.
pub(super) async fn wait_for_callback(
    listener: TcpListener,
    path: &str,
    timeout: Duration,
) -> Result<HashMap<String, String>, OAuthError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout(format!(
                "timed out waiting for OAuth callback on loopback {path}"
            )));
        }
        let (stream, _) = tokio::time::timeout(remaining, listener.accept())
            .await
            .map_err(|_| {
                OAuthError::Timeout(format!(
                    "timed out waiting for OAuth callback on loopback {path}"
                ))
            })?
            .map_err(OAuthError::Io)?;
        if let Some(params) = handle_connection(stream, path).await? {
            return Ok(params);
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    expected_path: &str,
) -> Result<Option<HashMap<String, String>>, OAuthError> {
    let mut buf = [0u8; 8192];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(0);
    let request = String::from_utf8_lossy(&buf[..n]);
    let request_line = request.lines().next().unwrap_or("");
    let target = request_line.split_whitespace().nth(1).unwrap_or("/");
    let (req_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    if req_path != expected_path {
        let _ = write_response(&mut stream, 404, "Not Found", "Unexpected callback path.").await;
        return Ok(None);
    }
    let params = parse_query(query);
    let error = params.get("error").cloned();
    let body = if let Some(err) = error.as_deref() {
        let code = sanitize_error_code(err);
        let desc = params
            .get("error_description")
            .map(|s| sanitize_error_detail(s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "authorization failed".to_string());
        format!(
            "Sign-in failed: {} — {}. You can close this tab.",
            html_escape(&code),
            html_escape(&desc)
        )
    } else {
        "Sign-in complete. You can close this browser tab and return to the terminal.".to_string()
    };
    let _ = write_response(&mut stream, 200, "OK", &body).await;
    Ok(Some(params))
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(url_decode(k), url_decode(v));
    }
    out
}

fn url_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &s[i + 1..i + 3];
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v as char);
                    i += 3;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            c => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    message: &str,
) -> std::io::Result<()> {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{reason}</title></head>\
         <body style=\"font-family:system-ui;padding:2rem\"><h1>{reason}</h1><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_code_and_state_from_callback() {
        let listener = bind_callback(0).await.unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            wait_for_callback(listener, "/auth/callback", Duration::from_secs(5))
                .await
                .unwrap()
        });
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                b"GET /auth/callback?code=abc%20123&state=xyz HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let params = handle.await.unwrap();
        assert_eq!(params.get("code").unwrap(), "abc 123");
        assert_eq!(params.get("state").unwrap(), "xyz");
    }

    #[tokio::test]
    async fn dropping_callback_future_immediately_cancels_and_releases_port() {
        let listener = bind_callback(0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = tokio::time::Instant::now();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(25),
            wait_for_callback(listener, "/auth/callback", Duration::from_secs(600)),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "outer cancellation should interrupt wait"
        );
        assert!(started.elapsed() < Duration::from_millis(500));
        // Port must be released immediately once the future is dropped.
        let rebound = bind_callback(port).await;
        assert!(rebound.is_ok(), "port {port} should be freed immediately");
    }
}
