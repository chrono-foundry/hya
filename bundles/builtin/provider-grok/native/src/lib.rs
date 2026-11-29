//! `hya/provider-grok`: the Grok Build CLI chat proxy provider kind
//! (`kind: grok-build`) with its OAuth login (`--type grok-build`).

use std::sync::Arc;

use hya_provider::ProviderKindEntry;

mod oauth;
mod protocol;

pub use oauth::GrokAuthFlow;
pub use protocol::GrokBuildProtocol;

/// The provider kinds this bundle registers.
#[must_use]
pub fn provider_kinds() -> Vec<ProviderKindEntry> {
    vec![ProviderKindEntry {
        protocol: Arc::new(GrokBuildProtocol),
        auth_flow: Some(Arc::new(GrokAuthFlow)),
    }]
}

hya_runtime_abi::export_native_bundle_v2!(|out| {
    out.providers.extend(provider_kinds());
});
