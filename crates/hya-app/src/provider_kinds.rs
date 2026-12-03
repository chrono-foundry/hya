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
    pub fn protocol(&self, label: &str) -> Option<&Arc<dyn Protocol>> {
        self.kinds.protocol(self.canonical(label))
    }

    /// Async wire codec of a negotiated v3 kind.
    #[must_use]
    pub fn host_codec(&self, label: &str) -> Option<&Arc<dyn HostProtocol>> {
        self.codecs.get(self.canonical(label))
    }

    /// Whether the kind or alias has a registered OAuth flow.
    #[must_use]
    pub fn supports_oauth(&self, label: &str) -> bool {
        self.kinds.supports_oauth(self.canonical(label))
    }

    /// Every accepted kind or alias, sorted by label.
    pub fn labels(&self) -> impl Iterator<Item = &str> {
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
pub async fn load(
    selection: &BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let active = crate::installed_bundle_refresh::resolve_active_bundles(selection, pure).await?;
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

/// Register the kinds of every installed native bundle that declares
/// the `providers` capability. A load failure is returned with the bundle ID.
fn register_installed(
    kinds: &mut ProviderKinds,
    installed: &[PreparedCatalog],
) -> anyhow::Result<()> {
    for bundle in installed.iter().flat_map(|catalog| catalog.bundles()) {
        if !bundle.runtime().is_some_and(|runtime| {
            runtime.kind == PreparedRuntimeKind::Native
                && matches!(
                    runtime.abi_version,
                    Some(2 | hya_tool_loader::ABI_VERSION_V3)
                )
                && runtime
                    .capabilities
                    .contains(&PreparedNativeCapability::Providers)
        }) {
            continue;
        }
        if hya_tool_loader::is_v3_bundle(bundle) {
            #[cfg(unix)]
            crate::native_v3::model_provider::register(kinds, bundle)?;
            #[cfg(not(unix))]
            hya_tool_loader::load_bundle_v3(bundle)?;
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const CORE: [&str; 3] = ["openai", "openai-compatible", "openai-completion"];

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
        register_installed(&mut kinds, &[installed("tools")]).unwrap();
        let error = register_installed(&mut kinds, &[installed("providers")]).unwrap_err();
        assert!(
            error.to_string().contains("acme/provider-demo"),
            "{error:#}"
        );
        assert_eq!(kinds.labels().collect::<Vec<_>>(), CORE);
    }
}
