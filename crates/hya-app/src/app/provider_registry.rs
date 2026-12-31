//! Provider kinds the runtime routes: core OpenAI-compatible plus enabled native and JS process bundles.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::engine::mount_table::ProviderClaim;
use crate::provider::http::host_codec::HostProtocol;
use crate::provider::process::ProcessProviderKind;
use crate::provider::{Protocol, ProviderKindEntry, ProviderKinds as AbiProviderKinds};

#[derive(Clone)]
pub struct ProviderKinds {
    kinds: AbiProviderKinds,
    aliases: BTreeMap<String, String>,
    codecs: BTreeMap<String, Arc<dyn HostProtocol>>,
    process_kinds: BTreeMap<String, Arc<ProcessProviderKind>>,
    // Readers keep each contributing generation alive, including a provider
    // bundle that currently exports no kinds. Only startup can reuse a host.
    // The install time decides who has a name.
    pub(super) leases: BTreeMap<String, (i64, Arc<dyn Send + Sync>)>,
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

/// Flow ids conventionally read `<vendor>-<plan>`. Suggest the same provider
/// name in the terminal and in the server's sign-in form.
pub fn suggested_oauth_id(oauth_type: &str) -> String {
    let vendor = oauth_type.split('-').next().filter(|s| !s.is_empty());
    suggested_provider_id(vendor.unwrap_or(oauth_type))
}

pub fn provider_id_chars(label: &str) -> impl Iterator<Item = char> {
    label.chars().map(|c| {
        if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '-'
        }
    })
}

/// Bundle kind and OAuth names allow more characters than provider ids.
pub fn suggested_provider_id(label: &str) -> String {
    let mut suggested: String = provider_id_chars(label).take(64).collect();
    if suggested == "hya" {
        suggested.push_str("-provider");
    }
    suggested
}

impl ProviderKinds {
    #[must_use]
    pub fn core() -> Self {
        Self {
            kinds: AbiProviderKinds::core(),
            aliases: BTreeMap::new(),
            codecs: BTreeMap::new(),
            process_kinds: BTreeMap::new(),
            leases: BTreeMap::new(),
        }
    }

    /// Give the protocol its names. The bus has settled who has them.
    pub fn register(&mut self, src: &str, entry: ProviderKindEntry) {
        self.kinds.register(src, entry);
    }

    fn register_claimed(&mut self, src: &str, mut entry: ProviderKindEntry, claim: ProviderClaim) {
        entry.auth_flow = entry.auth_flow.filter(|_| claim.oauth.is_some());
        self.register(src, entry);
        let kind = claim.protocol;
        let aliases = claim.aliases.into_iter();
        self.aliases
            .extend(aliases.map(|alias| (alias, kind.clone())));
    }

    #[cfg(all(unix, feature = "native-v3"))]
    pub(super) fn register_host(
        &mut self,
        src: &str,
        entry: ProviderKindEntry,
        codec: Arc<dyn HostProtocol>,
        claim: ProviderClaim,
    ) {
        self.codecs.insert(claim.protocol.clone(), codec);
        self.register_claimed(src, entry, claim);
    }

    pub(super) fn register_process(
        &mut self,
        src: &str,
        k: &Arc<ProcessProviderKind>,
        claim: ProviderClaim,
    ) {
        let entry = ProviderKindEntry {
            protocol: k.protocol_facts(),
            auth_flow: k.auth_flow(),
        };
        self.process_kinds
            .insert(claim.protocol.clone(), Arc::clone(k));
        self.register_claimed(src, entry, claim);
    }

    fn canon<'a>(&'a self, label: &'a str) -> &'a str {
        self.aliases.get(label).map_or(label, String::as_str)
    }

    pub(crate) fn protocol(&self, l: &str) -> Option<&Arc<dyn Protocol>> {
        self.kinds.protocol(self.canon(l))
    }

    /// Offered once under the protocol's own name, in menu order.
    pub fn protocols(&self) -> impl Iterator<Item = (&str, &dyn Protocol)> {
        self.labels().filter_map(|label| {
            let protocol = self.protocol(label)?;
            (protocol.kind() == label).then_some((label, protocol.as_ref()))
        })
    }

    pub(crate) fn host_codec(&self, l: &str) -> Option<&Arc<dyn HostProtocol>> {
        self.codecs.get(self.canon(l))
    }

    pub fn process_provider(&self, l: &str) -> Option<&Arc<ProcessProviderKind>> {
        self.process_kinds.get(self.canon(l))
    }

    /// Whether the process reaches its own service without a base URL.
    pub fn endpoint_optional(&self, l: &str) -> bool {
        self.process_provider(l)
            .is_some_and(|p| !p.info().effective_endpoint().is_required())
    }

    /// Process providers that need their own menu entry instead of an
    /// HTTP form. A registered OAuth flow already has a sign-in entry.
    pub fn endpointless_providers(&self) -> impl Iterator<Item = &ProcessProviderKind> {
        self.process_kinds
            .iter()
            .filter(|(kind, p)| {
                !self.supports_oauth(kind) && !p.info().effective_endpoint().is_required()
            })
            .map(|(_, p)| p.as_ref())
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

    pub(super) fn mark_unavailable(&mut self, id: &str, reason: String) {
        self.kinds.mark_unavailable(id, reason);
    }
}
