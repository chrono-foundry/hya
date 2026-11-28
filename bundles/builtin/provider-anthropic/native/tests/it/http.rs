//! Anthropic over the HTTP transport: auth headers, model-list pagination,
//! in-stream error frames, cache breakpoints, thinking, and the binding beta.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::StreamExt as _;
use hya_proto::{
    AgentName, Event, Message, MessageId, ModelRef, Part, PartId, SessionId, ToolCallId, ToolName,
    ToolPartState, ToolSchema,
};
use hya_provider::test_support::{
    catalog_headers, credential, fast_retry, request as req, sse_ok, start_scripted_server,
};
use hya_provider::{
    CatalogDiscoveryRequest, CompletionRequest, HttpProvider, Protocol, Provider as _,
    ProviderError, ReasoningEffort, discover_models,
};
use hya_provider_anthropic::AnthropicMessagesProtocol;
use serde_json::{Value, json};

fn route(
    id: &str,
    label: &str,
    base_url: &str,
    key: Option<String>,
    models: impl IntoIterator<Item = String>,
) -> Result<HttpProvider, ProviderError> {
    assert_eq!(label, "anthropic");
    HttpProvider::new(
        id,
        Arc::new(AnthropicMessagesProtocol),
        base_url,
        key.and_then(|key| credential(&key, None)),
        models,
    )
}

#[tokio::test]
async fn catalog_requests_send_api_key_and_version_headers() {
    let response = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let (base_url, _, requests) = start_scripted_server(vec![response.into(); 2]).await;
    for (auth, expected) in [
        (
            credential("AnthropicKey", None),
            vec!["x-api-key: AnthropicKey", "anthropic-version: 2023-06-01"],
        ),
        (None, vec!["anthropic-version: 2023-06-01"]),
    ] {
        discover_models(CatalogDiscoveryRequest::new(
            "test",
            Arc::new(AnthropicMessagesProtocol),
            &base_url,
            auth,
        ))
        .await;
        let requests = requests.lock().unwrap();
        assert_eq!(catalog_headers(requests.last().unwrap()), expected);
    }
}

#[test]
fn model_list_pagination_keeps_limit_and_cursor() {
    let endpoint = AnthropicMessagesProtocol
        .models_url("https://api.anthropic.com/v1")
        .unwrap();
    let first = AnthropicMessagesProtocol
        .models_page_url(&endpoint, None)
        .unwrap();
    assert_eq!(first, "https://api.anthropic.com/v1/models?limit=1000");
    let next = AnthropicMessagesProtocol
        .models_page_url(&endpoint, Some("cursor-1"))
        .unwrap();
    assert_eq!(
        next,
        "https://api.anthropic.com/v1/models?after_id=cursor-1"
    );
    let models = hya_provider::parse_catalog_payload(
        &AnthropicMessagesProtocol,
        &json!({"data": [{"id": "claude-x", "display_name": "Claude X"}]}),
    )
    .unwrap();
    assert_eq!(models[0].display_name.as_deref(), Some("Claude X"));
    assert_eq!(models[0].context_limit, None);
}

#[tokio::test]
async fn in_stream_error_frames_surface_once_without_replay() {
    const CONCURRENCY: &str = "Concurrency limit exceeded for account, please retry later";
    let anth_err = |kind: &str, msg: &str| {
        format!(
            "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"{msg}\"}}}}"
        )
    };
    let anth_ok = sse_ok(&[
        r#"data: {"type":"message_start","message":{}}"#,
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        r#"data: {"type":"message_stop"}"#,
    ]);

    // Zero-event in-stream errors never replay (rate limit, untyped gateway, overloaded, invalid_request, Responses failed).
    for (label, kind, model, frame, expected_status) in [
        (
            "rate_limit",
            "anthropic",
            "claude-sonnet-4",
            anth_err("rate_limit_error", CONCURRENCY),
            Some(429),
        ),
        (
            "untyped_gateway",
            "anthropic",
            "claude-sonnet-4",
            format!("data: {{\"error\":{{\"message\":\"{CONCURRENCY}\"}}}}"),
            None,
        ),
        (
            "overloaded",
            "anthropic",
            "claude-sonnet-4",
            anth_err("overloaded_error", "Overloaded"),
            None,
        ),
        (
            "invalid_request",
            "anthropic",
            "claude-sonnet-4",
            anth_err("invalid_request_error", "messages: field required"),
            Some(400),
        ),
    ] {
        let (url, conns, _) = start_scripted_server(vec![sse_ok(&[&frame]), anth_ok.clone()]).await;
        let provider = route("p", kind, &url, Some("t".into()), [model.into()])
            .unwrap()
            .with_retry(fast_retry(5));
        let events: Vec<_> = provider
            .stream(req(model), SessionId::new(), MessageId::new())
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(conns.load(Ordering::SeqCst), 1, "{label}");
        assert!(matches!(events.as_slice(), [Err(_)]), "{label}: {events:?}");
        if let Some(code) = expected_status {
            let Err(err @ ProviderError::HttpStatus { status, .. }) = &events[0] else {
                panic!("{label}: expected HttpStatus({code}), got {:?}", events[0]);
            };
            assert_eq!(*status, code, "{label}");
            if code == 400 {
                assert!(!err.is_retryable_before_stream());
            }
        }
    }

    // Post-delta in-stream rate limit keeps partial text and surfaces one 429 error without replay.
    let partial_frames = [
        r#"data: {"type":"message_start","message":{}}"#.to_string(),
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#.to_string(),
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}"#.to_string(),
        anth_err("rate_limit_error", CONCURRENCY),
    ];
    let refs: Vec<&str> = partial_frames.iter().map(String::as_str).collect();
    let (url, conns, _) = start_scripted_server(vec![sse_ok(&refs), anth_ok]).await;
    let provider = route(
        "p",
        "anthropic",
        &url,
        Some("t".into()),
        ["claude-sonnet-4".into()],
    )
    .unwrap()
    .with_retry(fast_retry(5));
    let events: Vec<_> = provider
        .stream(req("claude-sonnet-4"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(conns.load(Ordering::SeqCst), 1);
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Ok(Event::TextDelta { delta, .. }) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "partial");
    assert_eq!(events.iter().filter(|e| e.is_err()).count(), 1);
    assert!(matches!(
        events.last(),
        Some(Err(ProviderError::HttpStatus { status: 429, message, .. })) if message.contains(CONCURRENCY)
    ));
}

#[tokio::test]
async fn http_provider_anthropic_body_cache_breakpoints_thinking_and_binding_beta() {
    let sse = sse_ok(&[
        r#"data: {"type":"message_start","message":{"id":"msg_1","model":"claude-opus-4-7","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"mock anthropic delta"}}"#,
        r#"data: {"type":"content_block_stop","index":0}"#,
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        r#"data: {"type":"message_stop"}"#,
    ]);

    // 1. Anthropic cache_control breakpoints + headers + body.
    let (url, _, reqs) = start_scripted_server(vec![sse.clone(); 5]).await;
    let p_sonnet = route(
        "anthropic",
        "anthropic",
        &url,
        Some("test-token".into()),
        ["claude-sonnet-4-20250514".into()],
    )
    .unwrap();
    let r1 = CompletionRequest {
        system: Some("be helpful".into()),
        max_output_tokens: Some(128),
        messages: vec![Message::User {
            id: MessageId::new(),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "explain the file".into(),
            }],
        }],
        tools: vec![ToolSchema {
            name: ToolName::new("read"),
            description: "read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            output_schema: None,
        }],
        ..req("anthropic/claude-sonnet-4-20250514")
    };
    let evs: Vec<_> = p_sonnet
        .stream(r1, SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(evs.iter().any(
        |e| matches!(e, Ok(Event::TextDelta { delta, .. }) if delta == "mock anthropic delta")
    ));

    let turn2_messages = vec![
        Message::User {
            id: MessageId::new(),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "start".into(),
            }],
        },
        Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("build"),
            model: ModelRef::new("claude-opus-4-7"),
            parts: vec![
                Part::Reasoning {
                    id: PartId::new(),
                    text: "reason".into(),
                    provider_data: Some(
                        json!({"type": "thinking", "thinking": "reason", "signature": "sig_1"}),
                    ),
                },
                Part::Tool {
                    id: PartId::new(),
                    call_id: ToolCallId::new(),
                    name: ToolName::new("bash"),
                    state: ToolPartState::Completed {
                        input: json!({}),
                        output: json!("ok"),
                        time_ms: 1,
                    },
                    provider_data: Some(json!({"call_id": "toolu_1"})),
                },
            ],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        },
    ];

    // 2..5. thinking-binding-controls-2026-08-01 beta header matrix + signed thinking replay.
    let p_opus = route(
        "anthropic",
        "anthropic",
        &url,
        Some("t".into()),
        [
            "claude-opus-4-7".into(),
            "claude-sonnet-4-5-20250929".into(),
        ],
    )
    .unwrap();
    let mut merged_headers = BTreeMap::new();
    merged_headers.insert(
        "Anthropic-Beta".into(),
        "interleaved-thinking-2025-05-14".into(),
    );
    let matrix = [
        (
            "anthropic/claude-opus-4-7",
            turn2_messages.clone(),
            Some(ReasoningEffort::High),
            merged_headers,
            true,
        ),
        (
            "anthropic/claude-opus-4-7",
            vec![turn2_messages[0].clone()],
            Some(ReasoningEffort::High),
            BTreeMap::new(),
            false,
        ),
        (
            "anthropic/claude-opus-4-7",
            turn2_messages.clone(),
            Some(ReasoningEffort::Off),
            BTreeMap::new(),
            false,
        ),
        (
            "anthropic/claude-sonnet-4-5-20250929",
            turn2_messages,
            Some(ReasoningEffort::High),
            BTreeMap::new(),
            false,
        ),
    ];
    for (model, messages, reasoning, headers, _) in &matrix {
        let mut r = req(model);
        r.messages = messages.clone();
        r.reasoning = *reasoning;
        r.headers = headers.clone();
        let _ = p_opus
            .stream(r, SessionId::new(), MessageId::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
    }

    let cap = reqs.lock().unwrap();
    // Assert #1 cache breakpoints & headers.
    let lc0 = cap[0].headers.to_ascii_lowercase();
    assert!(lc0.contains("x-api-key: test-token") && lc0.contains("anthropic-version: 2023-06-01"));
    assert!(cap[0].raw.starts_with("POST /messages HTTP/1.1\r\n"));
    let b0: Value = serde_json::from_str(&cap[0].body).unwrap();
    assert_eq!(
        b0["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        b0["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        b0["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );

    // Assert #2 signed thinking before tool_use + beta header merge.
    let b1: Value = serde_json::from_str(&cap[1].body).unwrap();
    assert_eq!(
        b1["messages"][1]["content"][0],
        json!({"type": "thinking", "thinking": "reason", "signature": "sig_1"})
    );
    assert_eq!(b1["messages"][1]["content"][1]["type"], "tool_use");
    let beta_line = cap[1]
        .headers
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("anthropic-beta:"))
        .unwrap();
    assert!(beta_line.contains("interleaved-thinking-2025-05-14"));
    assert_eq!(
        beta_line
            .matches("thinking-binding-controls-2026-08-01")
            .count(),
        1
    );

    for (idx, (_, _, _, _, expect_beta)) in matrix.iter().enumerate() {
        let has_beta = cap[idx + 1]
            .headers
            .to_ascii_lowercase()
            .contains("thinking-binding-controls-2026-08-01");
        assert_eq!(has_beta, *expect_beta, "case {idx}");
    }
}
