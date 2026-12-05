//! Tool-result image attachment on OpenAI Chat: attached only on the
//! immediately following request, gated by model vision capability, and
//! bounded to 2 MiB.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_backend::provider::{OpenAiChatProtocol, Protocol};
use hya_e2e::provider_test_support::tool_images::{
    NOT_SHOWN, PNG, READ_TEXT, assert_images_follow_latest_tool_round, assert_not_sent_again,
    assert_tool_result_image_budget, continuing, read_image, text, tool,
};
use serde_json::json;

#[test]
fn chat_attaches_tool_result_images_on_first_round_only_and_gates_non_vision_models() {
    let read = read_image();
    let first = continuing(vec![vec![read.clone()]]);
    let second = continuing(vec![
        vec![read],
        vec![
            text("A chess board."),
            tool("bash", json!({"output": "ok"})),
        ],
    ]);

    // OpenAI Chat: follow-up user message after tool messages.
    let chat = OpenAiChatProtocol
        .encode_for_model(&first, None, true)
        .unwrap();
    let msgs = chat["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[2]["role"], "tool");
    assert_eq!(msgs[2]["content"], READ_TEXT);
    let call = msgs[1]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(
        msgs[3],
        json!({"role": "user", "content": [
            {"type": "text", "text": format!("Image from the result of tool call {call}:")},
            {"type": "image_url", "image_url": {"url": PNG}},
        ]})
    );
    assert_not_sent_again(
        &OpenAiChatProtocol
            .encode_for_model(&second, None, true)
            .unwrap(),
    );

    // Without image input (`false` or `encode()`): text only with NOT_SHOWN notice.
    let chat_no = OpenAiChatProtocol
        .encode_for_model(&first, None, false)
        .unwrap();
    assert_eq!(chat_no["messages"].as_array().unwrap().len(), 3);
    let s = chat_no["messages"][2]["content"].as_str().unwrap();
    assert!(s.starts_with(READ_TEXT) && s.contains(NOT_SHOWN), "{s}");
    assert_eq!(OpenAiChatProtocol.encode(&first).unwrap(), chat_no);
}

#[test]
fn chat_tool_result_images_enforce_two_mib_budget_preserving_first_image() {
    assert_tool_result_image_budget(&OpenAiChatProtocol);
}

#[test]
fn chat_tool_result_images_follow_latest_tool_round_only() {
    assert_images_follow_latest_tool_round(&OpenAiChatProtocol);
}
