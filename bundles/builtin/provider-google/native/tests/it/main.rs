//! Integration tests for `hya-provider-google`, built as one binary.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;
mod http;

#[test]
fn registers_kind_google() {
    let mut kinds = hya_provider::ProviderKinds::core();
    for entry in hya_provider_google::provider_kinds() {
        kinds.register("hya/provider-google", entry).unwrap();
    }
    let google = kinds.protocol("google").unwrap();
    assert_eq!(google.kind(), "google");
    assert!(!google.supports_tool_images());
    assert!(!kinds.supports_oauth("google"));
}
