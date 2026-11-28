//! `hya/provider-google`: the Gemini generateContent provider kind
//! (`kind: google`).

use std::sync::Arc;

use hya_provider::ProviderKindEntry;

mod protocol;

pub use protocol::{GoogleDecoder, GoogleProtocol, google_budget, google_thinking_level};

/// The provider kinds this bundle registers.
#[must_use]
pub fn provider_kinds() -> Vec<ProviderKindEntry> {
    vec![ProviderKindEntry {
        protocol: Arc::new(GoogleProtocol),
        auth_flow: None,
    }]
}

hya_runtime_abi::export_native_bundle_v2!(|out| {
    out.providers.extend(provider_kinds());
});
