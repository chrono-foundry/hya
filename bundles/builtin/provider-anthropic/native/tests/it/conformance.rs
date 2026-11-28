//! Anthropic Messages decoding and encoding: canonical events, thinking
//! signatures and replay, tool calls and errors, images, reasoning budgets.

use hya_proto::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, ToolCallId,
    ToolName, ToolPartState,
};
use hya_provider::test_support::{
    assert_canonical_text_tool_usage, assistant_tool_request, decode_frames as decode_with,
    finished_tokens, request as req, requested_call, summarize,
};
use hya_provider::{CompletionRequest, Protocol, ReasoningEffort, ReasoningReplayPolicy};
use hya_provider_anthropic::{AnthropicMessagesProtocol, anthropic_budget, anthropic_effort};
use serde_json::{Value, json};

#[test]
fn anthropic_meets_the_canonical_decoding_contract() {
    assert_canonical_text_tool_usage(
        &AnthropicMessagesProtocol,
        &[
            r#"{"type":"message_start","message":{}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello world"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ],
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":":\"/tmp/a\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ],
        &[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":13,"cache_creation_input_tokens":7,"cache_read_input_tokens":5}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
            r#"{"type":"message_stop"}"#,
        ],
        hya_proto::TokenUsage {
            input: 13,
            output: 4,
            reasoning: 0,
            cache_read: 5,
            cache_write: 7,
            reasoning_unknown: true,
        },
    );
    let streamed = decode_with(
        &AnthropicMessagesProtocol,
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":":\"/tmp/a\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ],
    );
    assert_eq!(
        summarize(&streamed),
        [
            "tool_start:read",
            "tool_input_delta",
            "tool_input_delta",
            "tool_call:read:{\"path\":\"/tmp/a\"}",
            "finish:ToolCalls",
        ]
    );
    assert!(finished_tokens(&streamed).is_none_or(|usage| usage.reasoning_unknown));
}

#[test]
fn anthropic_thinking_signature_deltas_redacted_and_multi_step_replay() {
    // 1. Decodes thinking + concatenated signature_delta + redacted_thinking + ignores input_transformations.
    let decoded = decode_with(
        &AnthropicMessagesProtocol,
        &[
            concat!(
                "{\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-opus-4-7\",",
                "\"usage\":{\"input_tokens\":10,\"output_tokens\":1},",
                "\"input_transformations\":[{\"type\":\"thinking_block_binding\",\"action\":\"removed\",\"reason\":\"prefix_mismatch\"}]}}",
            ),
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_1"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"_2"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"text"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"42"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
            r#"{"type":"message_stop"}"#,
        ],
    );
    assert_eq!(
        summarize(&decoded),
        [
            "reasoning_start",
            "reasoning_delta:plan",
            "reasoning_end",
            "reasoning_start",
            "reasoning_end",
            "text_start",
            "text_delta:42",
            "text_end",
            "finish:Stop",
        ]
    );
    let rdata: Vec<_> = decoded
        .iter()
        .filter_map(|e| match e {
            Event::ReasoningEnd { provider_data, .. } => provider_data.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(
        rdata,
        vec![
            &json!({"type": "thinking", "signature": "sig_1_2"}),
            &json!({"type": "redacted_thinking", "data": "opaque"}),
        ]
    );

    // 2. Replays two signed reasoning+tool steps in order, omits unsigned reasoning, keeps redacted.
    let mut steps = assistant_tool_request(json!({"step": 1}));
    let mut second = steps.messages[1].clone();
    if let Message::Assistant { parts, .. } = &mut steps.messages[1] {
        parts.insert(
            0,
            Part::Reasoning {
                id: PartId::new(),
                text: "unsigned".into(),
                provider_data: None,
            },
        );
        parts.insert(
            0,
            Part::Reasoning {
                id: PartId::new(),
                text: "first".into(),
                provider_data: Some(json!({"type": "thinking", "signature": "s1"})),
            },
        );
    }
    if let Message::Assistant { parts, .. } = &mut second {
        parts.insert(
            0,
            Part::Reasoning {
                id: PartId::new(),
                text: String::new(),
                provider_data: Some(json!({"type": "redacted_thinking", "data": "opaque"})),
            },
        );
        parts.insert(
            0,
            Part::Reasoning {
                id: PartId::new(),
                text: "second".into(),
                provider_data: Some(json!({"type": "thinking", "signature": "s2"})),
            },
        );
    }
    steps.messages.push(second);
    let encoded_msgs = AnthropicMessagesProtocol.encode(&steps).unwrap()["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        encoded_msgs
            .iter()
            .filter(|m| m["role"] == "assistant")
            .count(),
        2
    );
    assert_eq!(encoded_msgs[1]["content"][0]["signature"], "s1");
    assert_eq!(encoded_msgs[1]["content"][1]["type"], "text");
    assert_eq!(encoded_msgs[1]["content"][2]["type"], "tool_use");
    assert_eq!(encoded_msgs[3]["content"][0]["signature"], "s2");
    assert_eq!(encoded_msgs[3]["content"][1]["type"], "redacted_thinking");

    // 3. Swapped legacy final tool+text order still places text before tool_use and ends with tool_result.
    let mut swapped = assistant_tool_request(json!({}));
    if let Message::Assistant { parts, .. } = &mut swapped.messages[1] {
        parts.swap(0, 1);
    }
    let sm = AnthropicMessagesProtocol.encode(&swapped).unwrap()["messages"].clone();
    assert_eq!(sm.as_array().unwrap().len(), 3);
    assert_eq!(sm[1]["content"][0]["type"], "text");
    assert_eq!(sm[1]["content"][1]["type"], "tool_use");
    assert_eq!(sm[2]["role"], "user");

    // 4. Mid-conversation Message::System (compaction summary) stays in messages, not system prefix.
    let sys_req = CompletionRequest {
        system: Some("cached agent prefix".to_string()),
        messages: vec![
            Message::System {
                id: MessageId::new(),
                content: "HYA_COMPACTED_CONTEXT\nearlier work: edited lib.rs".to_string(),
            },
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "carry on".to_string(),
                }],
            },
        ],
        ..req("claude-sonnet-4")
    };
    let sys_body = AnthropicMessagesProtocol.encode(&sys_req).unwrap();
    assert_eq!(sys_body["system"], "cached agent prefix");
    let serialized = sys_body["messages"].to_string();
    assert!(serialized.contains("HYA_COMPACTED_CONTEXT"));
    assert!(serialized.contains("earlier work: edited lib.rs"));

    // 5. Upstream tool_use id (`toolu_01ABC`) preserved on same model, stripped across models.
    let tool_events = decode_with(
        &AnthropicMessagesProtocol,
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_01ABC","name":"read"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ],
    );
    let (part, call_id, pdata) = tool_events
        .iter()
        .find_map(|e| match e {
            Event::ToolCallRequested {
                part,
                call,
                provider_data,
                ..
            } => Some((*part, *call, provider_data.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(pdata, Some(json!({"call_id": "toolu_01ABC"})));

    let make_id_req = |served: &str, target: &str| CompletionRequest {
        messages: vec![
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "read a".into(),
                }],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model: ModelRef::new(served),
                parts: vec![Part::Tool {
                    id: part,
                    call_id,
                    name: ToolName::new("read"),
                    state: ToolPartState::Completed {
                        input: json!({"path": "a"}),
                        output: json!("hello"),
                        time_ms: 1,
                    },
                    provider_data: pdata.clone(),
                }],
                finish: Some(FinishReason::ToolCalls),
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
        ],
        ..req(target)
    };
    let same_id = AnthropicMessagesProtocol
        .encode(&make_id_req(
            "claude-sonnet-4-5",
            "anthropic/claude-sonnet-4-5#high",
        ))
        .unwrap();
    assert_eq!(same_id["messages"][1]["content"][0]["id"], "toolu_01ABC");
    assert_eq!(
        same_id["messages"][2]["content"][0]["tool_use_id"],
        "toolu_01ABC"
    );
    let cross_id = AnthropicMessagesProtocol
        .encode(&make_id_req("claude-sonnet-4-5", "claude-opus-4-6"))
        .unwrap();
    assert_eq!(
        cross_id["messages"][1]["content"][0]["id"],
        call_id.to_string()
    );
    assert_eq!(
        cross_id["messages"][2]["content"][0]["tool_use_id"],
        call_id.to_string()
    );
}

#[test]
fn anthropic_adaptive_thinking_block_binding_trailing_notices_and_legacy_gating() {
    let user_msg = Message::User {
        id: MessageId::new(),
        parts: vec![Part::Text {
            id: PartId::new(),
            text: "hi".to_string(),
        }],
    };

    // Turn 1 adaptive Claude 4.6..5.5: adaptive thinking, no block_binding, output_config.effort.
    for model_id in [
        "claude-sonnet-4-6",
        "claude-opus-4-7",
        "claude-sonnet-4-8-20260901",
        "claude-opus-5-5",
    ] {
        let mut r = req(model_id);
        r.messages = vec![user_msg.clone()];
        r.reasoning = Some(ReasoningEffort::XHigh);
        let body = AnthropicMessagesProtocol.encode(&r).unwrap();
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"}),
            "{model_id}"
        );
        assert!(body["thinking"].get("block_binding").is_none());
        assert_eq!(body["output_config"], json!({"effort": "xhigh"}));
        assert!(body["max_tokens"].as_u64().unwrap() >= 16_384);
    }

    // Turn 2+ with signed thinking, redacted_thinking, tool_use, and trailing bare user notices.
    let turn2_messages = vec![
        user_msg,
        Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("build"),
            model: ModelRef::new("claude-opus-4-7"),
            parts: vec![
                Part::Reasoning {
                    id: PartId::new(),
                    text: "still in current turn".to_string(),
                    provider_data: Some(json!({
                        "type": "thinking",
                        "thinking": "still in current turn",
                        "signature": "sig_keep"
                    })),
                },
                Part::Reasoning {
                    id: PartId::new(),
                    text: String::new(),
                    provider_data: Some(json!({
                        "type": "redacted_thinking",
                        "data": "opaque_redacted_blob"
                    })),
                },
                Part::Tool {
                    id: PartId::new(),
                    call_id: ToolCallId::new(),
                    name: ToolName::new("bash"),
                    state: ToolPartState::Completed {
                        input: json!({"command": "echo hi"}),
                        output: json!("ok"),
                        time_ms: 1,
                    },
                    provider_data: Some(json!({"call_id": "toolu_upstream_1"})),
                },
            ],
            finish: Some(FinishReason::ToolCalls),
            tokens: None,
            last_round: None,
            last_step_start: None,
        },
        Message::User {
            id: MessageId::new(),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "HEADLESS RUN — clock: 360s of 3600s used, 3240s left.".to_string(),
            }],
        },
        Message::User {
            id: MessageId::new(),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "[hya] Reasoning replay notice: dropped".to_string(),
            }],
        },
    ];

    let mut same = req("claude-opus-4-7");
    same.messages = turn2_messages.clone();
    same.reasoning = Some(ReasoningEffort::High);
    let same_body = AnthropicMessagesProtocol.encode(&same).unwrap();
    assert_eq!(
        same_body["thinking"],
        json!({
            "type": "adaptive",
            "display": "summarized",
            "block_binding": {"prefix_mismatch_behavior": "drop_block"}
        })
    );
    assert_eq!(same_body["output_config"], json!({"effort": "high"}));
    let same_msgs = same_body["messages"].as_array().unwrap();
    assert_eq!(same_msgs.len(), 3);
    assert_eq!(same_msgs[1]["content"][0]["signature"], "sig_keep");
    assert_eq!(same_msgs[1]["content"][1]["type"], "redacted_thinking");
    assert_eq!(same_msgs[1]["content"][2]["id"], "toolu_upstream_1");

    // Cross-model switch strips prior thinking & upstream tool id and omits block_binding.
    let mut switched = same.clone();
    switched.model = ModelRef::new("claude-sonnet-4-6");
    let sw_body = AnthropicMessagesProtocol.encode(&switched).unwrap();
    let sw_asst = sw_body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(sw_asst.len(), 1);
    assert_eq!(sw_asst[0]["type"], "tool_use");
    assert_ne!(sw_asst[0]["id"], "toolu_upstream_1");
    assert!(sw_body["thinking"].get("block_binding").is_none());

    // Legacy Claude <= 4.5 and non-Claude keep enabled+budget_tokens, no output_config/block_binding.
    for legacy_model in [
        "claude-sonnet-4-5-20250929",
        "claude-3-7-sonnet-20250219",
        "glm-5.3-flash",
    ] {
        let mut legacy = same.clone();
        legacy.model = ModelRef::new(legacy_model);
        if let Message::Assistant { model, .. } = &mut legacy.messages[1] {
            *model = ModelRef::new(legacy_model);
        }
        let body = AnthropicMessagesProtocol.encode(&legacy).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled", "{legacy_model}");
        assert!(body["thinking"]["budget_tokens"].as_u64().is_some());
        assert!(body["thinking"].get("block_binding").is_none());
        assert!(body.get("output_config").is_none());
    }
}

#[test]
fn anthropic_reasoning_budgets_and_efforts() {
    use ReasoningEffort as R;
    assert_eq!(anthropic_budget(R::High), Some(16000));
    assert_eq!(anthropic_budget(R::Max), Some(31999));
    assert_eq!(anthropic_budget(R::Minimal), None);
    assert_eq!(anthropic_budget(R::Off), None);

    assert_eq!(anthropic_effort(R::Off), None);
    assert_eq!(anthropic_effort(R::Minimal), Some("low"));
    assert_eq!(anthropic_effort(R::Low), Some("low"));
    assert_eq!(anthropic_effort(R::Medium), Some("medium"));
    assert_eq!(anthropic_effort(R::High), Some("high"));
    assert_eq!(anthropic_effort(R::XHigh), Some("xhigh"));
    assert_eq!(anthropic_effort(R::Max), Some("max"));
    assert_eq!(
        AnthropicMessagesProtocol.reasoning_variant_labels(),
        ["low", "medium", "high", "xhigh", "max"]
    );
}

#[test]
fn encoders_emit_reasoning_null_tool_inputs_and_structured_tool_errors() {
    // 1. Thinking only when reasoning is set.
    let mut r = req("m");
    r.reasoning = Some(ReasoningEffort::High);
    let a = AnthropicMessagesProtocol.encode(&r).unwrap();
    assert_eq!(a["thinking"]["type"], "enabled");
    assert_eq!(a["thinking"]["budget_tokens"], 16000);
    assert!(a["max_tokens"].as_u64().unwrap() > 16384);
    r.reasoning = None;
    assert!(
        AnthropicMessagesProtocol
            .encode(&r)
            .unwrap()
            .get("thinking")
            .is_none()
    );

    // 2. Tool call and result pairing; a null input becomes {}.
    let anth = AnthropicMessagesProtocol
        .encode(&assistant_tool_request(json!({"path": "a"})))
        .unwrap();
    let anth_msgs = anth["messages"].as_array().unwrap();
    assert_eq!(anth_msgs[1]["content"][1]["input"]["path"], "a");
    assert_eq!(anth_msgs[2]["content"][0]["is_error"], false);
    assert_eq!(
        anth_msgs[2]["content"][0]["tool_use_id"],
        anth_msgs[1]["content"][1]["id"]
    );
    assert_eq!(
        AnthropicMessagesProtocol
            .encode(&assistant_tool_request(Value::Null))
            .unwrap()["messages"][1]["content"][1]["input"],
        json!({})
    );

    // 3. A structured tool error is sent as its JSON with is_error.
    let structured = json!({
        "error": {"type": "unknown", "message": "Tool execution interrupted"},
        "content": [],
        "structured": {},
    });
    let err_req = CompletionRequest {
        messages: vec![Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("build"),
            model: ModelRef::new("test-model"),
            parts: vec![Part::Tool {
                id: PartId::new(),
                call_id: ToolCallId::new(),
                name: ToolName::new("bash"),
                state: ToolPartState::Error {
                    input: json!({"command": "sleep 10"}),
                    message: "denied".to_string(),
                    value: Some(structured.clone()),
                },
                provider_data: None,
            }],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        }],
        ..req("test-model")
    };
    let anth_err = AnthropicMessagesProtocol.encode(&err_req).unwrap();
    let result = &anth_err["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(
        result["content"],
        serde_json::to_string(&structured).unwrap()
    );
    assert_eq!(result["is_error"], true);
}

#[test]
fn image_content_is_a_base64_image_block() {
    let mut image_req = req("image-model");
    image_req.messages = vec![Message::User {
        id: MessageId::new(),
        parts: vec![
            Part::Text {
                id: PartId::new(),
                text: "inspect".to_string(),
            },
            Part::Media {
                id: PartId::new(),
                media_type: "image/png".to_string(),
                data: "data:image/png;base64,aGVsbG8=".to_string(),
                filename: Some("pixel.png".to_string()),
            },
        ],
    }];
    assert_eq!(
        AnthropicMessagesProtocol.encode(&image_req).unwrap()["messages"][0]["content"],
        json!([
            {"type": "text", "text": "inspect"},
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}
            },
        ])
    );
}

#[test]
fn decoder_records_invalid_tool_argument_json_and_replays_it_as_an_object() {
    const CUT_ARGS: &str = r#"{"command":"ec"#;
    const CUT_ERROR: &str = "EOF while parsing a string at line 1 column 14";
    const TRAILING_ARGS: &str = r#"{"ops":[]}}"#;
    const TRAILING_ERROR: &str = "trailing characters at line 1 column 11";
    let anthropic = |args: &str, stop: &str| {
        let args = serde_json::to_string(args).unwrap();
        decode_with(
            &AnthropicMessagesProtocol,
            &[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}"#,
                &format!(
                    r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{args}}}}}"#
                ),
                r#"{"type":"content_block_stop","index":0}"#,
                &format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}"}}}}"#),
                r#"{"type":"message_stop"}"#,
            ],
        )
    };
    for (label, events, err, finish) in [
        (
            "cut",
            anthropic(CUT_ARGS, "max_tokens"),
            CUT_ERROR,
            FinishReason::Length,
        ),
        (
            "trailing",
            anthropic(TRAILING_ARGS, "tool_use"),
            TRAILING_ERROR,
            FinishReason::ToolCalls,
        ),
    ] {
        let (input, reported) = requested_call(&events);
        assert_eq!(
            hya_provider::invalid_tool_arguments(&input),
            Some(err),
            "{label}"
        );
        assert_eq!(reported, finish, "{label}");

        let mut request = assistant_tool_request(input.clone());
        if let Message::Assistant { parts, .. } = &mut request.messages[1]
            && let Part::Tool { state, .. } = &mut parts[1]
        {
            *state = ToolPartState::Error {
                input: input.clone(),
                message: "arguments are not valid JSON".to_string(),
                value: None,
            };
        }
        assert_eq!(
            AnthropicMessagesProtocol.encode(&request).unwrap()["messages"][1]["content"][1]["input"],
            input,
            "{label}"
        );
    }
}

/// The encoder replays exactly the thinking blocks the signed-current-turn
/// policy counts: signed ones of the current turn.
#[test]
fn encoder_replays_the_reasoning_the_replay_policy_counts() {
    let user = |text: &str| Message::User {
        id: MessageId::new(),
        parts: vec![Part::Text {
            id: PartId::new(),
            text: text.into(),
        }],
    };
    let assistant = |parts| Message::Assistant {
        id: MessageId::new(),
        agent: AgentName::new("build"),
        model: ModelRef::new("test/model"),
        parts,
        finish: None,
        tokens: None,
        last_round: None,
        last_step_start: None,
    };
    let reasoning = |text: &str, signed: bool| Part::Reasoning {
        id: PartId::new(),
        text: text.into(),
        provider_data: signed.then(|| json!({"type": "thinking", "signature": "sig"})),
    };
    let messages = vec![
        user("q1"),
        assistant(vec![reasoning(&"o".repeat(400), true)]),
        user("q2"),
        assistant(vec![
            reasoning(&"c".repeat(400), true),
            reasoning(&"u".repeat(400), false),
        ]),
    ];
    let turn_start = hya_provider::current_turn_start(&messages);
    let counted: Vec<String> = messages
        .iter()
        .enumerate()
        .flat_map(|(i, m)| match m {
            Message::Assistant { parts, .. } => parts
                .iter()
                .filter(|p| ReasoningReplayPolicy::SignedCurrentTurn.replays(turn_start, i, p))
                .filter_map(|p| match p {
                    Part::Reasoning { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    let body = AnthropicMessagesProtocol
        .encode(&CompletionRequest {
            messages,
            max_output_tokens: Some(64),
            ..req("test/model")
        })
        .unwrap();
    let emitted: Vec<String> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "thinking")
        .map(|b| b["thinking"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(emitted, counted);
    assert_eq!(emitted, vec!["c".repeat(400)]);
}
