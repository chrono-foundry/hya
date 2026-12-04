use std::time::Duration;

use hya_api::v2 as pb;
use reqwest::{Client as HttpClient, Method, RequestBuilder};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ClientError;

/// The body argument of a call without a request body.
pub(crate) const NO_BODY: Option<&()> = None;

/// One base URL plus the HTTP client and ordinary request timeout shared by
/// [`crate::Client`] and [`crate::Sdk`].
pub(crate) struct HttpTransport {
    base: String,
    http: HttpClient,
    request_timeout: Option<Duration>,
}

impl HttpTransport {
    pub(crate) fn new(
        base: impl Into<String>,
        http: HttpClient,
        request_timeout: Option<Duration>,
    ) -> Self {
        Self {
            base: base.into(),
            http,
            request_timeout,
        }
    }

    /// The same transport with no request timeout.
    pub(crate) fn unbounded(&self) -> Self {
        Self::new(self.base.clone(), self.http.clone(), None)
    }

    pub(crate) fn request(
        &self,
        method: Method,
        path: &str,
        query: Option<&str>,
        timeout: Option<Duration>,
    ) -> RequestBuilder {
        let mut url = format!("{}{path}", self.base);
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        let request = self.http.request(method, url);
        match timeout {
            Some(timeout) => request.timeout(timeout),
            None => request,
        }
    }

    /// One JSON call under the ordinary request timeout.
    pub(crate) async fn call<Resp: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: Option<&str>,
        body: Option<&impl Serialize>,
    ) -> Result<Resp, ClientError> {
        self.call_with_timeout(method, path, query, body, self.request_timeout)
            .await
    }

    /// One JSON call: a non-2xx answer becomes [`ClientError::Api`] (the v2
    /// error body's code, or the HTTP status), an empty 2xx body decodes as
    /// `null`.
    async fn call_with_timeout<Resp: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: Option<&str>,
        body: Option<&impl Serialize>,
        timeout: Option<Duration>,
    ) -> Result<Resp, ClientError> {
        let mut request = self.request(method, path, query, timeout);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes)
                && let Some(error) = map.get("error")
                && let (Some(code), Some(message)) = (
                    error.get("code").and_then(Value::as_str),
                    error.get("message").and_then(Value::as_str),
                )
            {
                return Err(ClientError::Api {
                    code: code.to_owned(),
                    message: message.to_owned(),
                });
            }
            return Err(ClientError::Api {
                code: status.as_u16().to_string(),
                message: format!("{status}: {}", String::from_utf8_lossy(&bytes))
                    .trim_end()
                    .to_owned(),
            });
        }
        let bytes: &[u8] = if bytes.is_empty() { b"null" } else { &bytes };
        Ok(serde_json::from_slice(bytes)?)
    }

    /// `METHOD /v2/sessions/{session}/bundles/{bundle}/{path}` with a
    /// session, `METHOD /v2/bundles/{bundle}/api/{path}` without one.
    pub(crate) async fn bundle_api(
        &self,
        session: Option<&str>,
        bundle: &str,
        method: Method,
        path: &str,
        query: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value, ClientError> {
        let rel = path.trim_start_matches('/');
        let bundle = encode_component(bundle);
        let route = match session {
            Some(session) => format!(
                "/v2/sessions/{}/bundles/{bundle}/{rel}",
                encode_component(session)
            ),
            None => format!("/v2/bundles/{bundle}/api/{rel}"),
        };
        self.call(method, &route, query, body).await
    }

    pub(crate) async fn list_sessions(
        &self,
        project: Option<&str>,
        page: Option<&pb::PageRequest>,
    ) -> Result<pb::ListSessionsResponse, ClientError> {
        let query = join_query([
            project.map(|project| format!("projectId={}", encode_component(project))),
            page.map(page_query),
        ]);
        self.call(Method::GET, "/v2/sessions", query.as_deref(), NO_BODY)
            .await
    }

    pub(crate) async fn create_turn(
        &self,
        request: &pb::CreateTurnRequest,
    ) -> Result<pb::CreateTurnResponse, ClientError> {
        let path = format!("/v2/sessions/{}/turns", encode_component(&request.session));
        self.call(Method::POST, &path, None, Some(request)).await
    }

    /// `POST …/turns/{turn}/wait` (`timeoutMs` capped at 600,000) with no
    /// request timeout.
    pub(crate) async fn wait_turn(
        &self,
        request: &pb::WaitTurnRequest,
    ) -> Result<pb::TurnInfo, ClientError> {
        let path = format!(
            "/v2/sessions/{}/turns/{}/wait",
            encode_component(&request.session),
            encode_component(&request.turn)
        );
        let query = format!("timeoutMs={}", request.timeout_ms.min(600_000));
        self.call_with_timeout(Method::POST, &path, Some(&query), NO_BODY, None)
            .await
    }

    /// Admit a text prompt and wait up to 120 seconds for its terminal state.
    pub(crate) async fn prompt_text(
        &self,
        session: &str,
        text: impl Into<String>,
    ) -> Result<pb::TurnInfo, ClientError> {
        let admitted = self
            .create_turn(&pb::CreateTurnRequest {
                session: session.to_owned(),
                kind: Some(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
                    text: text.into(),
                    ..Default::default()
                })),
            })
            .await?;
        let turn = admitted
            .turn
            .filter(|turn| !turn.id.is_empty())
            .ok_or_else(|| ClientError::Api {
                code: "invalid_response".into(),
                message: "create turn response missing a turn ID".into(),
            })?;
        self.wait_turn(&pb::WaitTurnRequest {
            session: session.to_owned(),
            turn: turn.id,
            timeout_ms: 120_000,
        })
        .await
    }

    pub(crate) async fn replay_events(
        &self,
        session: &str,
        since_seq: Option<u64>,
        limit: u32,
        include_raw: bool,
    ) -> Result<pb::ListEventsResponse, ClientError> {
        let query = join_query([
            since_seq.map(|seq| format!("sinceSeq={seq}")),
            (limit != 0).then(|| format!("limit={limit}")),
            include_raw.then(|| "includeRaw=true".to_owned()),
        ]);
        let path = format!("/v2/sessions/{}/events", encode_component(session));
        self.call(Method::GET, &path, query.as_deref(), NO_BODY)
            .await
    }

    pub(crate) async fn respond_interaction(
        &self,
        id: &str,
        response: &pb::RespondInteractionRequest,
    ) -> Result<pb::RespondInteractionResponse, ClientError> {
        let path = format!("/v2/interactions/{}/respond", encode_component(id));
        self.call(Method::POST, &path, None, Some(response)).await
    }
}

/// The present parameters joined with `&`, `None` when there are none.
pub(crate) fn join_query<const N: usize>(params: [Option<String>; N]) -> Option<String> {
    let params: Vec<String> = params.into_iter().flatten().collect();
    (!params.is_empty()).then(|| params.join("&"))
}

/// `page.cursor=…&page.limit=…` for a paginated GET.
pub(crate) fn page_query(page: &pb::PageRequest) -> String {
    format!(
        "page.cursor={}&page.limit={}",
        encode_component(&page.cursor),
        page.limit
    )
}

/// Percent-encode one path segment or query value (RFC 3986 unreserved
/// characters pass through).
pub(crate) fn encode_component(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}
