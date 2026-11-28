//! Integration tests for `hya-provider-openai`, built as one binary.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;
mod http;
mod tool_result_images;

#[test]
fn registers_kind_openai_response_and_openai_codex() {
    let mut kinds = hya_provider::ProviderKinds::core();
    for entry in hya_provider_openai::provider_kinds() {
        kinds.register("hya/provider-openai", entry).unwrap();
    }
    for label in ["openai-response", "openai-codex"] {
        assert_eq!(kinds.protocol(label).unwrap().kind(), label);
        assert_eq!(kinds.protocol(label).unwrap().min_output_tokens(), 16);
        assert!(kinds.protocol(label).unwrap().compaction().is_some());
    }
    assert!(kinds.supports_oauth("openai-codex") && !kinds.supports_oauth("openai-response"));
    let hya_provider::OAuthKind { protocol, flow } = kinds.oauth_kind("openai-codex").unwrap();
    assert_eq!(protocol.kind(), "openai-codex");
    assert_eq!(flow.oauth_type(), "openai-codex");
    assert!(flow.supports_loopback());
    assert_eq!(
        flow.default_base_url(),
        "https://chatgpt.com/backend-api/codex"
    );
}
