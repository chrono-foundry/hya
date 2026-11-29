//! Tool-result images on Anthropic: inside the `tool_result` content, only
//! on the request right after their call, within 2 MiB.

use hya_provider::Protocol;
use hya_provider::test_support::tool_images::{
    NOT_SHOWN, READ_TEXT, assert_images_follow_latest_tool_round, assert_not_sent_again,
    assert_tool_result_image_budget, continuing, read_image, text, tool,
};
use hya_provider_anthropic::AnthropicMessagesProtocol;
use serde_json::json;

#[test]
fn anthropic_attaches_tool_result_images_on_first_round_only_and_gates_non_vision_models() {
    let read = read_image();
    let first = continuing(vec![vec![read.clone()]]);
    let second = continuing(vec![
        vec![read],
        vec![
            text("A chess board."),
            tool("bash", json!({"output": "ok"})),
        ],
    ]);

    // Anthropic: inside tool_result content array.
    let anth = AnthropicMessagesProtocol
        .encode_for_model(&first, None, true)
        .unwrap();
    let content = &anth["messages"][2]["content"][0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 2);
    assert_eq!(content[0], json!({"type": "text", "text": READ_TEXT}));
    assert_eq!(
        content[1],
        json!({"type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo=",
        }})
    );
    assert_not_sent_again(
        &AnthropicMessagesProtocol
            .encode_for_model(&second, None, true)
            .unwrap(),
    );

    let anth_no = AnthropicMessagesProtocol
        .encode_for_model(&first, None, false)
        .unwrap();
    let s = anth_no["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap();
    assert!(s.starts_with(READ_TEXT) && s.contains(NOT_SHOWN), "{s}");
    assert_eq!(AnthropicMessagesProtocol.encode(&first).unwrap(), anth_no);
}

#[test]
fn anthropic_tool_result_images_enforce_two_mib_budget_preserving_first_image() {
    assert_tool_result_image_budget(&AnthropicMessagesProtocol);
}

#[test]
fn anthropic_tool_result_images_follow_latest_tool_round_only() {
    assert_images_follow_latest_tool_round(&AnthropicMessagesProtocol);
}
