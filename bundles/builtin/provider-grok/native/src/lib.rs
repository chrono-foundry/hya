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
pub fn provider_kinds(version: &str) -> Vec<ProviderKindEntry> {
    vec![ProviderKindEntry {
        protocol: Arc::new(GrokBuildProtocol::new(version)),
        auth_flow: Some(Arc::new(GrokAuthFlow)),
    }]
}

hya_runtime_abi::export_native_bundle_v2!(|ctx, out| {
    out.providers.extend(provider_kinds(
        ctx.host_version().unwrap_or(env!("CARGO_PKG_VERSION")),
    ));
});
