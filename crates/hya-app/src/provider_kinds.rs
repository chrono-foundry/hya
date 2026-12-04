//! Provider kinds the runtime routes: the core OpenAI-compatible kind plus
//! the kinds every enabled installed provider bundle registers.

use std::{collections::BTreeMap, sync::Arc};

use hya_bundle::{BuiltinBundleSelection, Bundle, PreparedNativeCapability, PreparedRuntimeKind};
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
    bundles: BTreeMap<String, Arc<BundleKinds>>,
}

#[cfg(unix)]
pub(crate) struct NativeKind {
    pub(crate) entry: ProviderKindEntry,
    pub(crate) codec: Arc<dyn HostProtocol>,
    pub(crate) aliases: Vec<String>,
}

struct BundleKinds {
    digest: String,
    #[cfg(unix)]
    kinds: Vec<NativeKind>,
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
            bundles: BTreeMap::new(),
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
    fn register_host_codec(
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

    /// Reuse registrations for unchanged digests and assemble a replacement
    /// publication. A failed bundle leaves its previous registrations intact.
    pub(crate) fn reload_installed<'a>(
        &self,
        bundles: impl IntoIterator<Item = &'a Bundle>,
    ) -> (Option<Self>, Vec<(String, String)>) {
        let mut retained = BTreeMap::new();
        let mut replacements = BTreeMap::new();
        let mut errors = Vec::new();
        for bundle in bundles.into_iter().filter(|bundle| provides_kinds(bundle)) {
            let id = &bundle.identity().id;
            let previous = self.bundles.get(id);
            if let Some(previous) = previous.filter(|old| old.digest == bundle.digest()) {
                retained.insert(id.clone(), Arc::clone(previous));
                continue;
            }
            match BundleKinds::load(bundle) {
                Ok(kinds) => {
                    replacements.insert(id.clone(), Arc::new(kinds));
                }
                Err(error) => {
                    errors.push((id.clone(), format!("{error:#}")));
                    retained.extend(previous.map(|old| (id.clone(), Arc::clone(old))));
                }
            }
        }

        loop {
            if replacements.is_empty() && retained.len() == self.bundles.len() {
                return (None, errors);
            }
            let mut next = Self::core();
            let merged = retained
                .iter()
                .chain(&replacements)
                .try_for_each(|(id, kinds)| kinds.mount(&mut next, id));
            match merged {
                Ok(()) => {
                    retained.append(&mut replacements);
                    next.bundles = retained;
                    return (Some(next), errors);
                }
                Err(error) => {
                    // Only a replacement can collide. Mount retained entries first
                    // again after restoring the failed bundle's old registrations.
                    let id = error.bundle.clone();
                    errors.push((id.clone(), error.to_string()));
                    replacements.remove(&id);
                    if let Some(old) = self.bundles.get(&id) {
                        retained.insert(id, Arc::clone(old));
                    }
                }
            }
        }
    }
}

impl BundleKinds {
    fn load(bundle: &Bundle) -> anyhow::Result<Self> {
        #[cfg(not(unix))]
        hya_tool_loader::load_bundle_v3(bundle)?;
        Ok(Self {
            digest: bundle.digest().to_owned(),
            #[cfg(unix)]
            kinds: crate::native_v3::model_provider::load(bundle)?,
        })
    }

    fn mount(&self, kinds: &mut ProviderKinds, id: &str) -> Result<(), KindConflict> {
        #[cfg(unix)]
        for kind in &self.kinds {
            kinds.register_host_codec(id, kind.entry.clone(), kind.codec.clone(), &kind.aliases)?;
        }
        #[cfg(not(unix))]
        let _ = (kinds, id);
        Ok(())
    }
}

fn provides_kinds(bundle: &Bundle) -> bool {
    bundle.runtime().is_some_and(|runtime| {
        runtime.kind == PreparedRuntimeKind::Native
            && runtime
                .capabilities
                .contains(&PreparedNativeCapability::Providers)
    })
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
    let bundles = active
        .installed
        .iter()
        .flat_map(|catalog| catalog.bundles());
    for bundle in bundles.clone() {
        if let Some(runtime) = bundle
            .runtime()
            .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
        {
            hya_bundle::require_native_abi(&bundle.identity().id, runtime.abi_version)?;
        }
    }
    let core = ProviderKinds::core();
    let (kinds, errors) = core.reload_installed(bundles);
    if let Some((id, error)) = errors.into_iter().next() {
        anyhow::bail!("{id}: {error}");
    }
    Ok(Arc::new(kinds.unwrap_or(core)))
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_bundle::PreparedCatalog;

    const CORE: [&str; 3] = ["openai", "openai-compatible", "openai-completion"];

    fn installed(capabilities: &str) -> PreparedCatalog {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/provider-demo\n  version: 1.0.0\n  publisher: acme\nruntime:\n  kind: native\n  abi_version: 3\n  crate_dir: native\n  capabilities: [{capabilities}]\n"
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
        let kinds = ProviderKinds::core();
        let (next, errors) = kinds.reload_installed(installed("tools").bundles());
        assert!(next.is_none() && errors.is_empty());
        let (next, errors) = kinds.reload_installed(installed("providers").bundles());
        assert!(next.is_none());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "acme/provider-demo");
        assert_eq!(kinds.labels().collect::<Vec<_>>(), CORE);
    }
}
