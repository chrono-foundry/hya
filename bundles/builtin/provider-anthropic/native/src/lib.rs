//! `hya/provider-anthropic`: the Anthropic Messages provider kind
//! (`kind: anthropic`).

use std::sync::Arc;

use hya_provider::ProviderKindEntry;

mod decoder;
mod protocol;

pub use decoder::AnthropicDecoder;
pub use protocol::{AnthropicMessagesProtocol, anthropic_budget, anthropic_effort};

/// The provider kinds this bundle registers.
#[must_use]
pub fn provider_kinds() -> Vec<ProviderKindEntry> {
    vec![ProviderKindEntry {
        protocol: Arc::new(AnthropicMessagesProtocol),
        auth_flow: None,
    }]
}

hya_runtime_abi::export_native_bundle_v2!(|out| {
    out.providers.extend(provider_kinds());
});
