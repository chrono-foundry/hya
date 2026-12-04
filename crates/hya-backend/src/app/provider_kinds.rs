//! Provider kinds the runtime routes: the core OpenAI-compatible kind plus
//! the kinds every enabled installed provider bundle registers.

use std::{collections::BTreeMap, sync::Arc};

use hya_bundle::{
    BuiltinBundleSelection, PreparedCatalog, PreparedNativeCapability, PreparedRuntimeKind,
};
use hya_provider::{
    KindConflict, Protocol, ProviderKindEntry, ProviderKinds as AbiProviderKinds,
    http::host_codec::HostProtocol,
};

/// Host provider publication. ABI v2 kinds and v3 codec state are registered
/// together without extending the lockstep provider registry.
#[derive(Clone)]
pub struct ProviderKinds {
    kinds: AbiProviderKinds,
    aliases: BTreeMap<String, String>,
    codecs: BTreeMap<String, Arc<dyn HostProtocol>>,
}

impl std::ops::Deref for ProviderKinds {
    type Target = AbiProviderKinds;

    fn deref(&self) -> &Self::Target {
        &self.kinds
    }
}

impl ProviderKinds {
    /// Core provider kinds without installed bundles.
    #[must_use]
    pub fn core() -> Self {
        Self {
            kinds: AbiProviderKinds::core(),
            aliases: BTreeMap::new(),
            codecs: BTreeMap::new(),
        }
    }

    /// Register an in-process provider kind.
    pub fn register(&mut self, source: &str, entry: ProviderKindEntry) -> Result<(), KindConflict> {
        for label in
            std::iter::once(entry.protocol.kind()).chain(entry.protocol.aliases().iter().copied())
        {
            if let Some(existing) = self.aliases.get(label) {
                return Err(conflict(source, label, existing));
            }
        }
        self.kinds.register(source, entry)
    }

    #[cfg(unix)]
    pub(crate) fn register_host_codec(
        &mut self,
        source: &str,
        entry: ProviderKindEntry,
        codec: Arc<dyn HostProtocol>,
        aliases: &[String],
    ) -> Result<(), KindConflict> {
        let kind = entry.protocol.kind().to_owned();
        let mut seen = std::collections::HashSet::from([kind.as_str()]);
        for label in aliases {
            if !seen.insert(label.as_str()) {
                return Err(conflict(source, label, source));
            }
            if let Some(existing) = self.protocol(label) {
                return Err(conflict(source, label, existing.kind()));
            }
        }
        self.register(source, entry)?;
        for label in aliases {
            self.aliases.insert(label.clone(), kind.clone());
        }
        self.codecs.insert(kind, codec);
        Ok(())
    }

    fn canonical<'a>(&'a self, label: &'a str) -> &'a str {
        self.aliases.get(label).map_or(label, String::as_str)
    }

    /// Protocol facts for a registered kind or alias.
    #[must_use]
    pub(crate) fn protocol(&self, label: &str) -> Option<&Arc<dyn Protocol>> {
        self.kinds.protocol(self.canonical(label))
    }

    /// Async wire codec of a negotiated v3 kind.
    #[must_use]
    pub(crate) fn host_codec(&self, label: &str) -> Option<&Arc<dyn HostProtocol>> {
        self.codecs.get(self.canonical(label))
    }

    /// Whether the kind or alias has a registered OAuth flow.
    #[must_use]
    pub(crate) fn supports_oauth(&self, label: &str) -> bool {
        self.kinds.supports_oauth(self.canonical(label))
    }

    /// Every accepted kind or alias, sorted by label.
    pub(crate) fn labels(&self) -> impl Iterator<Item = &str> {
        let mut labels = self
            .kinds
            .labels()
            .chain(self.aliases.keys().map(String::as_str))
            .collect::<Vec<_>>();
        labels.sort_unstable();
        labels.into_iter()
    }
}

fn conflict(source: &str, label: &str, existing: &str) -> KindConflict {
    KindConflict {
        what: "kind",
        name: label.into(),
        bundle: source.into(),
        existing: existing.into(),
    }
}

/// Load core provider kinds and the kinds registered by enabled installed bundles.
///
/// # Errors
/// The registry cannot be read, a provider bundle fails to load, or kinds collide.
pub(crate) async fn load(
    selection: &BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let active =
        crate::app::installed_bundle_refresh::resolve_active_bundles(selection, pure).await?;
    let mut kinds = ProviderKinds::core();
    register_installed(&mut kinds, &active.installed)?;
    Ok(Arc::new(kinds))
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
/// `--bare` and `--pure` exclude installed bundles.
///
/// # Errors
/// Same as [`load`], or `config.toml` / `HYA_BUILTIN_BUNDLES` cannot be read or
/// parsed when `!bare`.
pub(crate) async fn load_for_flags(bare: bool, pure: bool) -> anyhow::Result<Arc<ProviderKinds>> {
    load_for_selection(bare, None, pure).await
}

/// [`load`] honoring global `--bare`, `--bundles`, `HYA_BUILTIN_BUNDLES`,
/// `config.toml` `bundles.builtin`, and `--pure`.
///
/// # Errors
/// Same as [`load`], or the bundle selection cannot be resolved or parsed.
pub(crate) async fn load_for_selection(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let selection = crate::app::builtin_selection_for(bare, bundles)?;
    load(&selection, pure).await
}

/// Register the kinds of every installed native bundle that declares
/// the `providers` capability. A load failure is returned with the bundle ID.
fn register_installed(
    kinds: &mut ProviderKinds,
    installed: &[PreparedCatalog],
) -> anyhow::Result<()> {
    for bundle in installed.iter().flat_map(|catalog| catalog.bundles()) {
        let Some(runtime) = bundle
            .runtime()
            .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
        else {
            continue;
        };
        hya_bundle::require_native_abi(&bundle.identity().id, runtime.abi_version)?;
        if !runtime
            .capabilities
            .contains(&PreparedNativeCapability::Providers)
        {
            continue;
        }
        #[cfg(unix)]
        crate::app::native_v3::model_provider::register(kinds, bundle)?;
        #[cfg(not(unix))]
        crate::tool_loader::load_bundle_v3(bundle)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const CORE: [&str; 3] = ["openai", "openai-compatible", "openai-completion"];

    fn installed(capabilities: &str) -> PreparedCatalog {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/provider-demo\n  version: 1.0.0\n  publisher: acme\nruntime:\n  kind: native\n  abi_version: 3\n  crate_dir: native\n  capabilities: [{capabilities}]\n"
        );
        hya_bundle::prepare::prepare_package(hya_bundle::BundleSource::new(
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
        register_installed(&mut kinds, &[installed("tools")]).unwrap();
        let error = register_installed(&mut kinds, &[installed("providers")]).unwrap_err();
        assert!(
            error.to_string().contains("acme/provider-demo"),
            "{error:#}"
        );
        assert_eq!(kinds.labels().collect::<Vec<_>>(), CORE);
    }
}
