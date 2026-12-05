//! Provider kinds the runtime routes: core OpenAI-compatible plus enabled native bundles.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::app::installed_bundle_refresh::{ActiveBundles, resolve_active_bundles};
#[cfg(unix)]
use crate::app::native_v3::{Negotiated, descriptor_cache};
use crate::bundle::{
    BuiltinBundleSelection, Bundle, PreparedNativeCapability, PreparedRuntimeKind,
};
use crate::provider::http::host_codec::HostProtocol;
use crate::provider::{
    KindConflict, Protocol, ProviderKindEntry, ProviderKinds as AbiProviderKinds,
};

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
    pub(crate) generation: Arc<Negotiated>,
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

fn conflict(src: &str, name: &str, existing: &str) -> KindConflict {
    KindConflict {
        what: "kind",
        name: name.into(),
        bundle: src.into(),
        existing: existing.into(),
    }
}

impl ProviderKinds {
    #[must_use]
    pub fn core() -> Self {
        Self {
            kinds: AbiProviderKinds::core(),
            aliases: BTreeMap::new(),
            codecs: BTreeMap::new(),
            bundles: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, src: &str, entry: ProviderKindEntry) -> Result<(), KindConflict> {
        for l in
            std::iter::once(entry.protocol.kind()).chain(entry.protocol.aliases().iter().copied())
        {
            if let Some(ex) = self.aliases.get(l) {
                return Err(conflict(src, l, ex));
            }
        }
        self.kinds.register(src, entry)
    }

    #[cfg(unix)]
    fn register_host(&mut self, src: &str, k: &NativeKind) -> Result<(), KindConflict> {
        let kind = k.entry.protocol.kind().to_owned();
        let mut seen = std::collections::HashSet::from([kind.as_str()]);
        for l in &k.aliases {
            if !seen.insert(l.as_str()) {
                return Err(conflict(src, l, src));
            }
            if let Some(ex) = self.protocol(l) {
                return Err(conflict(src, l, ex.kind()));
            }
        }
        self.register(src, k.entry.clone())?;
        self.aliases
            .extend(k.aliases.iter().map(|l| (l.clone(), kind.clone())));
        self.codecs.insert(kind, k.codec.clone());
        Ok(())
    }

    fn canon<'a>(&'a self, label: &'a str) -> &'a str {
        self.aliases.get(label).map_or(label, String::as_str)
    }

    pub(crate) fn protocol(&self, l: &str) -> Option<&Arc<dyn Protocol>> {
        self.kinds.protocol(self.canon(l))
    }

    pub(crate) fn host_codec(&self, l: &str) -> Option<&Arc<dyn HostProtocol>> {
        self.codecs.get(self.canon(l))
    }

    pub(crate) fn supports_oauth(&self, l: &str) -> bool {
        self.kinds.supports_oauth(self.canon(l))
    }

    pub(crate) fn labels(&self) -> impl Iterator<Item = &str> {
        let mut v: Vec<_> = self
            .kinds
            .labels()
            .chain(self.aliases.keys().map(String::as_str))
            .collect();
        v.sort_unstable();
        v.into_iter()
    }

    #[cfg(unix)]
    pub(crate) fn preloaded(&self, b: &Bundle, official: bool) -> Option<Arc<Negotiated>> {
        let l = self.bundles.get(&b.identity().id)?;
        (l.digest == b.digest() && l.official == official).then(|| Arc::clone(&l.generation))
    }

    pub(crate) fn replacement(
        &self,
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Option<Self>, KindConflict> {
        let same = bundles.len() == self.bundles.len()
            && bundles.iter().all(|(id, n)| {
                self.bundles
                    .get(id)
                    .is_some_and(|o| BundleKinds::same_gen(o, n))
            });
        if same {
            return Ok(None);
        }
        Self::from_bundles(bundles).map(Some)
    }

    pub(crate) fn from_bundles(
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Self, KindConflict> {
        let mut kinds = Self::core();
        for (id, b) in &bundles {
            b.mount(&mut kinds, id)?;
        }
        kinds.bundles = bundles;
        Ok(kinds)
    }
}

impl BundleKinds {
    fn same_gen(a: &Arc<Self>, b: &Arc<Self>) -> bool {
        #[cfg(unix)]
        return Arc::ptr_eq(&a.generation, &b.generation);
        #[cfg(not(unix))]
        Arc::ptr_eq(a, b)
    }

    #[cfg(any(test, not(unix)))]
    pub(crate) fn load(b: &Bundle, official: bool) -> anyhow::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::negotiated(
            b,
            official,
            Arc::new(Negotiated::load(b, official)?),
        ));
        #[cfg(not(unix))]
        {
            let _ = official;
            crate::tool_loader::load_bundle_v3(b)?;
            Ok(Self {})
        }
    }

    #[cfg(unix)]
    pub(crate) fn negotiated(b: &Bundle, official: bool, generation: Arc<Negotiated>) -> Self {
        Self {
            digest: b.digest().to_owned(),
            generation,
            official,
        }
    }

    fn mount(&self, kinds: &mut ProviderKinds, id: &str) -> Result<(), KindConflict> {
        #[cfg(unix)]
        for k in &self.generation.kinds {
            kinds.register_host(id, k)?;
        }
        #[cfg(not(unix))]
        let _ = (kinds, id);
        Ok(())
    }
}

pub(crate) async fn load(
    sel: &BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    load_from_active(&resolve_active_bundles(sel, pure).await?).await
}

pub(crate) async fn load_from_active(active: &ActiveBundles) -> anyhow::Result<Arc<ProviderKinds>> {
    let mut specs = Vec::new();
    for cat in &active.installed {
        for b in cat.bundles() {
            let Some(rt) = b
                .runtime()
                .filter(|r| r.kind == PreparedRuntimeKind::Native)
            else {
                continue;
            };
            crate::bundle::require_native_abi(&b.identity().id, rt.abi_version)?;
            if rt
                .capabilities
                .contains(&PreparedNativeCapability::Providers)
            {
                let id = b.identity().id.clone();
                let off =
                    crate::bundle::BundleCatalog::from_verified_catalogs(&[cat])?.is_official(&id);
                specs.push((id, b.clone(), off));
            }
        }
    }
    let mut bundles = BTreeMap::new();
    #[cfg(unix)]
    {
        let mut misses = Vec::new();
        for (id, b, off) in specs {
            match Negotiated::try_load_cached(&b, off)
                .map_err(|e| anyhow::anyhow!("{id}: {e:#}"))?
            {
                Some(neg) => {
                    bundles.insert(
                        id,
                        Arc::new(BundleKinds::negotiated(&b, off, Arc::new(neg))),
                    );
                }
                None => misses.push((id, b, off)),
            }
        }
        if !misses.is_empty() {
            let tasks = misses.into_iter().map(|(id, b, off)| {
                tokio::task::spawn_blocking(move || {
                    let res = Negotiated::load_eager_with_pending(&b, off)
                        .map_err(|e| anyhow::anyhow!("{id}: {e:#}"))?;
                    Ok::<_, anyhow::Error>((id, b, off, res))
                })
            });
            let mut pending = Vec::new();
            for j in futures::future::join_all(tasks).await {
                let (id, b, off, (neg, ent)) =
                    j.map_err(|e| anyhow::anyhow!("join provider bundle load task: {e}"))??;
                if let Some(ent) = ent {
                    pending.push(ent);
                }
                bundles.insert(
                    id,
                    Arc::new(BundleKinds::negotiated(&b, off, Arc::new(neg))),
                );
            }
            descriptor_cache::store_batch(pending);
        }
    }
    #[cfg(not(unix))]
    for (id, b, off) in specs {
        bundles.insert(
            id,
            Arc::new(BundleKinds::load(&b, off).map_err(|e| anyhow::anyhow!("{id}: {e:#}"))?),
        );
    }
    Ok(Arc::new(ProviderKinds::from_bundles(bundles)?))
}

pub async fn configured() -> anyhow::Result<Arc<ProviderKinds>> {
    load_for_selection(false, None, false).await
}

pub(crate) async fn load_for_selection(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Arc<ProviderKinds>> {
    load(&crate::app::builtin_selection_for(bare, bundles)?, pure).await
}
