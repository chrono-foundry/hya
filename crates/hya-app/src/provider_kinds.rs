//! Provider kinds the runtime routes: the core OpenAI-compatible kind plus
//! the kinds every enabled provider bundle registers.

use std::sync::Arc;

use hya_bundle::{BuiltinBundleSelection, PreparedNativeCapability, PreparedRuntimeKind};
use hya_provider::ProviderKinds;
use hya_runtime_abi::AbiError;

/// The core kinds plus the kinds of every enabled first-party bundle that
/// declares the `providers` capability, loaded from its native library.
///
/// A disabled provider bundle, or an enabled one whose library is missing,
/// registers nothing and is recorded with the reason on the result, so the
/// providers it would serve are published as unsupported instead of taking
/// every provider offline.
///
/// # Errors
/// A provider library fails to load for another reason (ABI digest,
/// registration), or two kinds share a label, alias, or OAuth type.
pub fn load(selection: &BuiltinBundleSelection) -> anyhow::Result<Arc<ProviderKinds>> {
    let mut kinds = ProviderKinds::core();
    for id in provider_bundles() {
        if !selection.is_enabled(id) {
            kinds.mark_unavailable(id, "disabled");
            continue;
        }
        let regs = match hya_tool_loader::load_v2(id, hya_tool_loader::noop_host_runtime()) {
            Ok(regs) => regs,
            Err(AbiError::DisabledOrMissing { detail, .. }) => {
                kinds.mark_unavailable(id, detail);
                continue;
            }
            Err(error) => anyhow::bail!("load {id}: {error}"),
        };
        for entry in regs.providers {
            kinds.register(id, entry)?;
        }
    }
    Ok(Arc::new(kinds))
}

/// [`load`] for the active `config.yaml`'s bundle selection.
///
/// # Errors
/// Same as [`load`].
pub fn configured() -> anyhow::Result<Arc<ProviderKinds>> {
    load(&crate::config::configured_builtin_bundles())
}

/// The present first-party bundles whose native runtime declares `providers`,
/// in first-party order.
pub(crate) fn provider_bundles() -> impl Iterator<Item = &'static str> {
    hya_bundle::FIRST_PARTY_BUNDLES
        .iter()
        .copied()
        .filter(|id| {
            hya_bundle::first_party_bundle_optional(id)
                .ok()
                .flatten()
                .and_then(|catalog| catalog.bundles().first())
                .and_then(|bundle| bundle.runtime())
                .is_some_and(|runtime| {
                    runtime.kind == PreparedRuntimeKind::Native
                        && runtime
                            .capabilities
                            .contains(&PreparedNativeCapability::Providers)
                })
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const CORE: [&str; 3] = ["openai", "openai-compatible", "openai-completion"];

    #[test]
    fn bare_selection_resolves_only_core_kinds() {
        let bare = load(&BuiltinBundleSelection::bare()).unwrap();
        assert_eq!(bare.labels().collect::<Vec<_>>(), CORE);
        let unavailable = bare.unavailable().collect::<Vec<_>>();
        assert_eq!(
            unavailable,
            [
                ("hya/provider-anthropic", "disabled"),
                ("hya/provider-google", "disabled"),
                ("hya/provider-openai", "disabled"),
                ("hya/provider-grok", "disabled"),
            ]
        );
    }

    /// `cargo test -p hya-app` does not build the provider libraries, so an
    /// enabled provider bundle is either loaded (built in the same Cargo
    /// invocation) or recorded as missing; it never fails the load.
    #[test]
    fn missing_provider_library_marks_its_kinds_unsupported() {
        let mut anthropic = BuiltinBundleSelection::bare();
        anthropic.enable.push("hya/provider-anthropic".into());
        let kinds = load(&anthropic).unwrap();
        match kinds.protocol("anthropic") {
            Some(protocol) => assert_eq!(protocol.kind(), "anthropic"),
            None => {
                let (_, reason) = kinds
                    .unavailable()
                    .find(|(id, _)| *id == "hya/provider-anthropic")
                    .unwrap();
                assert!(reason.contains("hya_provider_anthropic"), "{reason}");
            }
        }
    }
}
