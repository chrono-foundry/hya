//! Integration tests for `hya-provider-anthropic`, built as one binary.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;
mod http;
mod output_limits;
mod tool_result_images;

#[test]
fn registers_kind_anthropic() {
    let mut kinds = hya_provider::ProviderKinds::core();
    for entry in hya_provider_anthropic::provider_kinds() {
        kinds.register("hya/provider-anthropic", entry).unwrap();
    }
    assert_eq!(kinds.protocol("anthropic").unwrap().kind(), "anthropic");
    assert!(!kinds.supports_oauth("anthropic"));
    assert!(kinds.protocol("anthropic").unwrap().supports_prompt_cache());
}
