//! `hya/provider-openai`: the OpenAI Responses (`kind: openai-response`) and
//! ChatGPT Codex subscription (`kind: openai-codex`) provider kinds, with the
//! Codex OAuth login (`--type openai-codex`).

use std::sync::Arc;

use hya_provider::ProviderKindEntry;

mod oauth;
mod protocol;

pub use hya_provider_openai_core::OpenAiResponsesProtocol;
pub use oauth::CodexAuthFlow;
pub use protocol::OpenAiCodexProtocol;

/// The provider kinds this bundle registers.
#[must_use]
pub fn provider_kinds() -> Vec<ProviderKindEntry> {
    vec![
        ProviderKindEntry {
            protocol: Arc::new(OpenAiResponsesProtocol),
            auth_flow: None,
        },
        ProviderKindEntry {
            protocol: Arc::new(OpenAiCodexProtocol),
            auth_flow: Some(Arc::new(CodexAuthFlow)),
        },
    ]
}

hya_runtime_abi::export_native_bundle_v2!(|out| {
    out.providers.extend(provider_kinds());
});
