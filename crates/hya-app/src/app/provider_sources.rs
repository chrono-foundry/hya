//! Mount negotiated providers and reuse a verified, preloaded host during startup.
//! Ordinary lookups retain the serving generations without getting access to the hosts.
use super::provider_registry::ProviderKinds;
use crate::app::bundle_runtime::{ProcessProviderHost, ProviderPeer};
#[cfg(all(unix, feature = "native-v3"))]
use crate::app::native_generation::{Negotiated, model_provider};
use crate::bundle::Bundle;
use crate::engine::mount_table::{ProviderClaim, ProviderOffer, elect_providers};
use crate::provider::process::ProcessProviderKind;
use std::{collections::BTreeMap, sync::Arc};

fn process_kinds(host: &Arc<ProcessProviderHost>) -> Vec<Arc<ProcessProviderKind>> {
    let owner: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(host) as _;
    host.host
        .providers()
        .into_iter()
        .map(|(conn, info)| {
            Arc::new(ProcessProviderKind::new(conn, info).with_owner(Arc::clone(&owner)))
        })
        .collect()
}

pub(crate) enum BundleKinds {
    #[cfg(all(unix, feature = "native-v3"))]
    Native {
        digest: String,
        generation: Arc<Negotiated>,
        kinds: Vec<model_provider::NativeKind>,
        official: bool,
    },
    Process {
        digest: String,
        host: Arc<ProcessProviderHost>,
        kinds: Vec<Arc<ProcessProviderKind>>,
    },
}

/// A startup snapshot pairs the published kinds and their source handles.
/// After the first refresh, only the registry's generation leases are needed.
pub(crate) struct StartupProviders {
    pub(super) kinds: Arc<ProviderKinds>,
    pub(super) bundles: BTreeMap<String, Arc<BundleKinds>>,
}

impl std::fmt::Debug for StartupProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kinds.fmt(f)
    }
}

impl StartupProviders {
    /// The kinds that the startup pass read from this same peer.
    fn read_from(&self, id: &str, peer: &ProviderPeer) -> Option<Arc<BundleKinds>> {
        let kinds = self.bundles.get(id)?;
        let same = match (kinds.as_ref(), peer) {
            #[cfg(all(unix, feature = "native-v3"))]
            (BundleKinds::Native { generation, .. }, ProviderPeer::Native(g)) => {
                Arc::ptr_eq(generation, g)
            }
            (BundleKinds::Process { host, .. }, ProviderPeer::Process(h)) => Arc::ptr_eq(host, h),
            #[cfg(all(unix, feature = "native-v3"))]
            _ => false,
        };
        same.then(|| Arc::clone(kinds))
    }

    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn preloaded(&self, b: &Bundle, official: bool) -> Option<Arc<Negotiated>> {
        let l = self.bundles.get(&b.identity().id)?;
        match l.as_ref() {
            BundleKinds::Native {
                digest,
                generation,
                official: off,
                ..
            } if *digest == b.digest() && *off == official => Some(Arc::clone(generation)),
            _ => None,
        }
    }

    pub(crate) fn preloaded_process(
        &self,
        b: &Bundle,
        config_digest: Option<[u8; 32]>,
        official: bool,
    ) -> Option<Arc<ProcessProviderHost>> {
        let l = self.bundles.get(&b.identity().id)?;
        match l.as_ref() {
            BundleKinds::Process { digest, host, .. }
                if *digest == b.digest()
                    && host.config_digest == config_digest
                    && host.official == official =>
            {
                Some(Arc::clone(host))
            }
            _ => None,
        }
    }
}

impl ProviderKinds {
    /// The kinds of `bundles`, or `None` when these are them.
    pub(crate) fn replacement(
        &self,
        bundles: &BTreeMap<String, Arc<BundleKinds>>,
        installed_at: &BTreeMap<String, i64>,
    ) -> Option<Self> {
        let same = bundles.len() == self.leases.len()
            && bundles.iter().all(|(id, source)| {
                self.leases.get(id).is_some_and(|(time, old)| {
                    *time == time_of(installed_at, id) && Arc::ptr_eq(old, &source.lease())
                })
            });
        (!same).then(|| Self::from_bundles(bundles, installed_at))
    }

    pub(crate) fn from_bundles(
        bundles: &BTreeMap<String, Arc<BundleKinds>>,
        installed_at: &BTreeMap<String, i64>,
    ) -> Self {
        let mut kinds = Self::core();
        let offers = bundles.iter().map(|(id, source)| ProviderOffer {
            bundle: id.clone(),
            installed_at: time_of(installed_at, id),
            claims: source.claims(),
        });
        for (id, claim) in elect_providers(offers.collect()).0 {
            bundles[&id].mount(&mut kinds, &id, claim);
        }
        for (id, source) in bundles {
            let lease = (time_of(installed_at, id), source.lease());
            kinds.leases.insert(id.clone(), lease);
        }
        kinds
    }
}

fn time_of(installed_at: &BTreeMap<String, i64>, id: &str) -> i64 {
    installed_at.get(id).copied().unwrap_or_default()
}

impl BundleKinds {
    /// Rebuilding a bundle wrapper around the same live host is a no-op.
    /// Even identical bundle bytes can start a different process or native peer.
    fn lease(&self) -> Arc<dyn Send + Sync> {
        match self {
            #[cfg(all(unix, feature = "native-v3"))]
            Self::Native { generation, .. } => generation.clone(),
            Self::Process { host, .. } => host.clone(),
        }
    }

    #[cfg(all(test, unix, feature = "native-v3"))]
    pub(crate) fn load(b: &Bundle, official: bool) -> anyhow::Result<Self> {
        Self::negotiated(
            b,
            official,
            Arc::new(Negotiated::load(&b.clone().into(), official)?),
        )
    }

    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn negotiated(
        b: &Bundle,
        official: bool,
        generation: Arc<Negotiated>,
    ) -> anyhow::Result<Self> {
        let flows = Arc::new(model_provider::Flows::default());
        let kinds = model_provider::registrations(b, &generation.loaded, &flows)?;
        generation
            .oauth
            .set(flows.offer())
            .map_err(|_| anyhow::anyhow!("{} already serves its providers", b.identity().id))?;
        Ok(Self::Native {
            digest: b.digest().to_owned(),
            generation,
            kinds,
            official,
        })
    }

    pub(crate) fn from_peer(
        b: &Bundle,
        official: bool,
        peer: ProviderPeer,
        startup: Option<&StartupProviders>,
    ) -> anyhow::Result<Arc<Self>> {
        #[cfg(not(all(unix, feature = "native-v3")))]
        let _ = official;
        if let Some(kinds) = startup.and_then(|s| s.read_from(&b.identity().id, &peer)) {
            return Ok(kinds);
        }
        Ok(Arc::new(match peer {
            #[cfg(all(unix, feature = "native-v3"))]
            ProviderPeer::Native(generation) => Self::negotiated(b, official, generation)?,
            ProviderPeer::Process(host) => Self::process(b, host),
        }))
    }

    pub(crate) fn process(b: &Bundle, host: Arc<ProcessProviderHost>) -> Self {
        let kinds = process_kinds(&host);
        Self::Process {
            digest: b.digest().to_owned(),
            host,
            kinds,
        }
    }

    /// The names that the bundle wants for its providers.
    pub(crate) fn claims(&self) -> Vec<ProviderClaim> {
        match self {
            #[cfg(all(unix, feature = "native-v3"))]
            Self::Native { kinds, .. } => kinds
                .iter()
                .map(|k| ProviderClaim {
                    protocol: k.entry.protocol.kind().to_owned(),
                    aliases: k.aliases.clone(),
                    oauth: k.entry.auth_flow.as_ref().map(|f| f.oauth_type().into()),
                })
                .collect(),
            Self::Process { kinds, .. } => kinds
                .iter()
                .map(|k| ProviderClaim {
                    protocol: k.kind().to_owned(),
                    aliases: k.aliases().to_vec(),
                    oauth: k.auth_flow().map(|f| f.oauth_type().into()),
                })
                .collect(),
        }
    }

    /// Register the provider that `claim` came from, under the names it got.
    fn mount(&self, kinds: &mut ProviderKinds, id: &str, claim: ProviderClaim) {
        match self {
            #[cfg(all(unix, feature = "native-v3"))]
            Self::Native { kinds: native, .. } => {
                let same =
                    |k: &&model_provider::NativeKind| k.entry.protocol.kind() == claim.protocol;
                if let Some(k) = native.iter().find(same) {
                    kinds.register_host(id, k.entry.clone(), Arc::clone(&k.codec), claim);
                }
            }
            Self::Process { kinds: process, .. } => {
                if let Some(k) = process.iter().find(|k| k.kind() == claim.protocol) {
                    kinds.register_process(id, k, claim);
                }
            }
        }
    }
}
