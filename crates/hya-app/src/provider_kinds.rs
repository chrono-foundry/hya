//! Provider kinds the runtime routes: the core OpenAI-compatible kind plus
//! the kinds every enabled provider bundle registers, first-party or installed.

use std::sync::Arc;

use hya_bundle::{
    BuiltinBundleSelection, PreparedCatalog, PreparedNativeCapability, PreparedRuntimeKind,
};
use hya_provider::ProviderKinds;
use hya_runtime_abi::AbiError;
use hya_tool_loader::LoadError;

use crate::installed_bundle_refresh::ActiveBundles;

/// The core kinds plus the kinds of every enabled bundle that declares the
/// `providers` capability: the unshadowed first-party ones and, unless `pure`,
/// the enabled installed native bundles, read from the bundle registry the
/// engine loads installed bundles from.
///
/// # Errors
/// As [`first_party`]; the bundle registry cannot be read; or an installed
/// provider bundle fails to load (no library, ABI digest, registration).
pub async fn load(
    selection: &BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let active = crate::installed_bundle_refresh::resolve_active_bundles(selection, pure).await?;
    Ok(Arc::new(load_from_active(selection, &active)?))
}

fn load_from_active(
    selection: &BuiltinBundleSelection,
    active: &ActiveBundles,
) -> anyhow::Result<ProviderKinds> {
    let mut kinds = ProviderKinds::core();
    for id in provider_bundles() {
        if active.shadowed_first_party.contains(id) {
            continue;
        }
        if !selection.is_enabled(id) || active.disabled.contains(id) {
            kinds.mark_unavailable(id, "disabled");
            continue;
        }
        load_first_party_provider(&mut kinds, id)?;
    }
    let installed_refs = active.installed.iter().collect::<Vec<_>>();
    register_installed(&mut kinds, &installed_refs)?;
    Ok(kinds)
}

fn load_first_party_provider(kinds: &mut ProviderKinds, id: &'static str) -> anyhow::Result<()> {
    let loaded = match hya_tool_loader::load_native_bundles(
        &hya_tool::ToolRegistry::default(),
        &[id],
        hya_tool_loader::noop_host_runtime(),
    ) {
        Ok(loaded) => loaded,
        Err(LoadError::Library {
            error: AbiError::DisabledOrMissing { detail, .. },
            ..
        }) => {
            kinds.mark_unavailable(id, detail);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    for entry in loaded.into_iter().flat_map(|(_, regs)| regs.providers) {
        kinds.register(id, entry)?;
    }
    Ok(())
}

/// The core kinds plus the kinds of every enabled first-party bundle that
/// declares the `providers` capability, loaded through the one native load
/// path ([`hya_tool_loader::load_native_bundles`]).
///
/// A disabled provider bundle, or an enabled one whose library is missing,
/// registers nothing and is recorded with the reason on the result, so the
/// providers it would serve are published as unsupported instead of taking
/// every provider offline.
///
/// # Errors
/// A provider library fails to load for another reason (ABI digest,
/// registration), or two kinds share a label, alias, or OAuth type.
pub fn first_party(selection: &BuiltinBundleSelection) -> anyhow::Result<ProviderKinds> {
    let mut kinds = ProviderKinds::core();
    for id in provider_bundles() {
        if !selection.is_enabled(id) {
            kinds.mark_unavailable(id, "disabled");
            continue;
        }
        load_first_party_provider(&mut kinds, id)?;
    }
    Ok(kinds)
}

/// [`load`] for the active `config.toml`'s bundle selection (or
/// `HYA_BUILTIN_BUNDLES`), with installed bundles.
///
/// # Errors
/// Same as [`load`], or `config.toml` / `HYA_BUILTIN_BUNDLES` cannot be read or
/// parsed.
pub async fn configured() -> anyhow::Result<Arc<ProviderKinds>> {
    load_for_selection(false, None, false).await
}

/// [`load`] honoring global `--bare` and `--pure` flags: `--bare` forces the
/// empty built-in selection without reading `config.toml`, else uses
/// `HYA_BUILTIN_BUNDLES` or the active `config.toml` `bundles.builtin`;
/// `--pure` excludes installed bundles.
///
/// # Errors
/// Same as [`load`], or `config.toml` / `HYA_BUILTIN_BUNDLES` cannot be read or
/// parsed when `!bare`.
pub async fn load_for_flags(bare: bool, pure: bool) -> anyhow::Result<Arc<ProviderKinds>> {
    load_for_selection(bare, None, pure).await
}

/// [`load`] honoring global `--bare`, `--bundles`, `HYA_BUILTIN_BUNDLES`,
/// `config.toml` `bundles.builtin`, and `--pure`.
///
/// # Errors
/// Same as [`load`], or the bundle selection cannot be resolved or parsed.
pub async fn load_for_selection(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let selection = crate::builtin_selection_for(bare, bundles)?;
    load(&selection, pure).await
}

/// Register the kinds of every installed native ABI v2 bundle that declares
/// the `providers` capability. Unlike a first-party library, an installed
/// one ships in its package, so a load failure is an error.
fn register_installed(
    kinds: &mut ProviderKinds,
    installed: &[&PreparedCatalog],
) -> anyhow::Result<()> {
    for bundle in installed.iter().flat_map(|catalog| catalog.bundles()) {
        if !bundle.runtime().is_some_and(|runtime| {
            runtime.kind == PreparedRuntimeKind::Native
                && runtime.abi_version == Some(2)
                && runtime
                    .capabilities
                    .contains(&PreparedNativeCapability::Providers)
        }) {
            continue;
        }
        let id = bundle.identity().id.as_str();
        // Only the provider kinds are kept; the engine registers the bundle's
        // tools when it loads the bundle again (the library is cached).
        let regs = hya_tool_loader::load_installed_native_bundle(
            &hya_tool::ToolRegistry::default(),
            bundle,
            hya_tool_loader::noop_host_runtime(),
        )
        .map_err(anyhow::Error::msg)?;
        for entry in regs.providers {
            kinds.register(id, entry)?;
        }
    }
    Ok(())
}

/// The present first-party bundles whose native runtime declares `providers`,
/// in first-party order.
pub(crate) fn provider_bundles() -> impl Iterator<Item = &'static str> {
    #[cfg(test)]
    hya_bundle_prepare::install_source_preparer();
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
        let bare = first_party(&BuiltinBundleSelection::bare()).unwrap();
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
        let kinds = first_party(&anthropic).unwrap();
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

    fn installed(capabilities: &str) -> PreparedCatalog {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/provider-demo\n  version: 1.0.0\n  publisher: acme\nruntime:\n  kind: native\n  abi_version: 2\n  crate_dir: native\n  capabilities: [{capabilities}]\n"
        );
        hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            "provider-demo",
            vec![
                hya_bundle::SourceFile::new("bundle.yaml", manifest.into_bytes()),
                hya_bundle::SourceFile::new(
                    "native/Cargo.toml",
                    b"[package]\nname = \"p\"\n".as_slice(),
                ),
            ],
        ))
        .unwrap()
    }

    /// An installed bundle that declares `providers` is loaded for its kinds,
    /// so a package without its library fails instead of being skipped.
    #[test]
    fn installed_provider_bundle_is_loaded_not_dropped() {
        let mut kinds = ProviderKinds::core();
        register_installed(&mut kinds, &[&installed("tools")]).unwrap();
        let error = register_installed(&mut kinds, &[&installed("providers")]).unwrap_err();
        assert!(
            error.to_string().contains("acme/provider-demo"),
            "{error:#}"
        );
        assert_eq!(kinds.labels().collect::<Vec<_>>(), CORE);
    }

    #[test]
    fn installed_same_id_and_override_shadow_first_party_provider_bundle() {
        let mut selection = BuiltinBundleSelection::bare();
        selection.enable.push("hya/provider-anthropic".into());

        // Same-ID replacement without `providers` capability suppresses first-party
        // `hya/provider-anthropic` without loading it or marking it disabled.
        let same_id = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            "anthropic-replacement",
            vec![hya_bundle::SourceFile::new(
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/provider-anthropic\n  version: 9.0.0\n  publisher: local\n"
                    .as_slice(),
            )],
        ))
        .unwrap();
        let active = crate::installed_bundle_refresh::resolve_active_bundles_from(
            &selection,
            vec![same_id],
            std::collections::BTreeSet::new(),
        )
        .unwrap();
        assert!(
            active
                .shadowed_first_party
                .contains("hya/provider-anthropic")
        );
        let kinds = load_from_active(&selection, &active).unwrap();
        assert!(kinds.protocol("anthropic").is_none());
        assert!(
            kinds
                .unavailable()
                .all(|(id, _)| id != "hya/provider-anthropic"),
            "shadowed builtin must not be marked disabled/unavailable"
        );

        // Replacement with a different id declaring `overrides: hya/provider-anthropic`
        // also shadows first-party `hya/provider-anthropic`.
        let via_override = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            "anthropic-override",
            vec![hya_bundle::SourceFile::new(
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/my-anthropic\n  version: 1.0.0\n  publisher: acme\noverrides: hya/provider-anthropic\n"
                    .as_slice(),
            )],
        ))
        .unwrap();
        let active = crate::installed_bundle_refresh::resolve_active_bundles_from(
            &selection,
            vec![via_override],
            std::collections::BTreeSet::new(),
        )
        .unwrap();
        assert!(
            active
                .shadowed_first_party
                .contains("hya/provider-anthropic")
        );
        let kinds = load_from_active(&selection, &active).unwrap();
        assert!(kinds.protocol("anthropic").is_none());
        assert!(
            kinds
                .unavailable()
                .all(|(id, _)| id != "hya/provider-anthropic")
        );
    }
}
