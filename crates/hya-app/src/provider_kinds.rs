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

pub(crate) struct BundleKinds {
    #[cfg(unix)]
    digest: String,
    #[cfg(unix)]
    pub(crate) generation: Arc<crate::native_v3::Negotiated>,
    #[cfg(unix)]
    official: bool,
}

impl std::fmt::Debug for ProviderKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.labels()).finish()
    }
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

    #[cfg(unix)]
    pub(crate) fn preloaded(
        &self,
        bundle: &Bundle,
        official: bool,
    ) -> Option<Arc<crate::native_v3::Negotiated>> {
        let loaded = self.bundles.get(&bundle.identity().id)?;
        (loaded.digest == bundle.digest() && loaded.official == official)
            .then(|| Arc::clone(&loaded.generation))
    }

    pub(crate) fn replacement(
        &self,
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Option<Self>, KindConflict> {
        if bundles.len() == self.bundles.len()
            && bundles.iter().all(|(id, next)| {
                self.bundles
                    .get(id)
                    .is_some_and(|old| BundleKinds::same_generation(old, next))
            })
        {
            return Ok(None);
        }
        Self::from_bundles(bundles).map(Some)
    }

    pub(crate) fn from_bundles(
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Self, KindConflict> {
        let mut kinds = Self::core();
        for (id, bundle) in &bundles {
            bundle.mount(&mut kinds, id)?;
        }
        kinds.bundles = bundles;
        Ok(kinds)
    }
}

impl BundleKinds {
    fn same_generation(old: &Arc<Self>, next: &Arc<Self>) -> bool {
        #[cfg(unix)]
        return Arc::ptr_eq(&old.generation, &next.generation);
        #[cfg(not(unix))]
        Arc::ptr_eq(old, next)
    }

    #[cfg(any(test, not(unix)))]
    pub(crate) fn load(bundle: &Bundle, official: bool) -> anyhow::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::negotiated(
            bundle,
            official,
            Arc::new(crate::native_v3::Negotiated::load(bundle, official)?),
        ));
        #[cfg(not(unix))]
        {
            let _ = official;
            hya_tool_loader::load_bundle_v3(bundle)?;
            Ok(Self {})
        }
    }

    #[cfg(unix)]
    pub(crate) fn negotiated(
        bundle: &Bundle,
        official: bool,
        generation: Arc<crate::native_v3::Negotiated>,
    ) -> Self {
        Self {
            digest: bundle.digest().to_owned(),
            generation,
            official,
        }
    }

    fn mount(&self, kinds: &mut ProviderKinds, id: &str) -> Result<(), KindConflict> {
        #[cfg(unix)]
        for kind in &self.generation.kinds {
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
    load_from_active(&active).await
}

/// Load core provider kinds and the kinds registered by an already-resolved
/// [`crate::installed_bundle_refresh::ActiveBundles`] set.
///
/// Uses cached native `DescribeResponse` manifests to register lazy provider
/// proxies without calling `dlopen` at startup; any cache misses are loaded in
/// parallel across blocking worker threads and persisted in one batch.
///
/// # Errors
/// A provider bundle fails compatibility or loading checks, or kinds collide.
pub(crate) async fn load_from_active(
    active: &crate::installed_bundle_refresh::ActiveBundles,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let mut provider_specs = Vec::new();
    for catalog in &active.installed {
        for bundle in catalog.bundles() {
            if let Some(runtime) = bundle
                .runtime()
                .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
            {
                hya_bundle::require_native_abi(&bundle.identity().id, runtime.abi_version)?;
            }
            if provides_kinds(bundle) {
                let id = bundle.identity().id.clone();
                let verified = hya_bundle::BundleCatalog::from_verified_catalogs(&[catalog])?;
                let official = verified.is_official(&id);
                provider_specs.push((id, bundle.clone(), official));
            }
        }
    }

    let mut bundles = BTreeMap::new();
    #[cfg(unix)]
    {
        let mut misses = Vec::new();
        for (id, bundle, official) in provider_specs {
            match crate::native_v3::Negotiated::try_load_cached(&bundle, official)
                .map_err(|error| anyhow::anyhow!("{id}: {error:#}"))?
            {
                Some(negotiated) => {
                    let kinds = BundleKinds::negotiated(&bundle, official, Arc::new(negotiated));
                    bundles.insert(id, Arc::new(kinds));
                }
                None => {
                    misses.push((id, bundle, official));
                }
            }
        }
        if !misses.is_empty() {
            let handles = misses
                .into_iter()
                .map(|(id, bundle, official)| {
                    tokio::task::spawn_blocking(move || {
                        let loaded = crate::native_v3::Negotiated::load_eager_with_pending(
                            &bundle, official,
                        )
                        .map_err(|error| anyhow::anyhow!("{id}: {error:#}"))?;
                        Ok::<_, anyhow::Error>((id, bundle, official, loaded))
                    })
                })
                .collect::<Vec<_>>();
            let results = futures::future::join_all(handles).await;
            let mut pending = Vec::new();
            for joined in results {
                let (id, bundle, official, (negotiated, entry)) = joined.map_err(|error| {
                    anyhow::anyhow!("join provider bundle load task: {error}")
                })??;
                if let Some(entry) = entry {
                    pending.push(entry);
                }
                let kinds = BundleKinds::negotiated(&bundle, official, Arc::new(negotiated));
                bundles.insert(id, Arc::new(kinds));
            }
            crate::native_v3::descriptor_cache::store_batch(pending);
        }
    }
    #[cfg(not(unix))]
    {
        for (id, bundle, official) in provider_specs {
            let kinds = BundleKinds::load(&bundle, official)
                .map_err(|error| anyhow::anyhow!("{id}: {error:#}"))?;
            bundles.insert(id, Arc::new(kinds));
        }
    }
    Ok(Arc::new(ProviderKinds::from_bundles(bundles)?))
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

    #[test]
    fn installed_provider_bundle_is_loaded_not_dropped() {
        let catalog = installed("providers");
        assert!(BundleKinds::load(&catalog.bundles()[0], false).is_err());
        assert_eq!(ProviderKinds::core().labels().collect::<Vec<_>>(), CORE);
    }
}
