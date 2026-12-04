use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hya_bundle_trust::TrustTier;

use crate::{
    Bundle, BundleError, ExportKind, PreparedAgent, PreparedCatalog, PreparedResource,
    prepared::validate_bundle_hook_local_id,
};

const SEMANTIC_IDENTITY_DOMAIN_V1: &[u8] = b"hya.bundle-catalog.semantic-identity/v1";

/// A single catalog entry and the provenance verified for its prepared bytes.
#[derive(Clone)]
pub struct BundleCatalogEntry {
    bundle: Arc<Bundle>,
    verified: Option<(String, TrustTier)>,
}

impl BundleCatalogEntry {
    /// Keep the retained payload's provenance within the current entry's trust.
    #[must_use]
    pub fn restrict_trust(mut self, current: &Self) -> Self {
        if let Some((_, tier)) = &mut self.verified
            && *tier == TrustTier::Official
            && current
                .verified
                .as_ref()
                .is_none_or(|(_, tier)| *tier != TrustTier::Official)
        {
            *tier = TrustTier::Local;
        }
        self
    }

    /// The prepared bundle payload.
    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }
}

/// Pure immutable catalog built only from prepared installable bundle data.
#[derive(Debug)]
pub struct BundleCatalog {
    bundles: Vec<Arc<Bundle>>,
    verified: BTreeMap<String, (String, TrustTier)>,
    official: BTreeSet<String>,
    full_tool_plane: BTreeSet<String>,
    agents: BTreeMap<String, (usize, usize)>,
    resources: BTreeMap<(ExportKind, String), (usize, usize)>,
    local_resources: BTreeMap<(String, ExportKind, String), String>,
    semantic_identity_v1: Option<Vec<u8>>,
}

impl BundleCatalog {
    /// Build a catalog by indexing already-prepared installable payloads.
    ///
    /// Rejects duplicate bundle/Agent ids, namespace/alias collisions, two
    /// `default_agent` declarers, and unsupported hook declarations. Empty
    /// input is valid.
    pub fn from_prepared(bundles: &[Bundle]) -> Result<Self, BundleError> {
        Self::from_shared(bundles.iter().cloned().map(Arc::new).collect())
    }

    fn from_shared(bundles: Vec<Arc<Bundle>>) -> Result<Self, BundleError> {
        let mut catalog = Self {
            bundles,
            verified: BTreeMap::new(),
            official: BTreeSet::new(),
            full_tool_plane: BTreeSet::new(),
            agents: BTreeMap::new(),
            resources: BTreeMap::new(),
            local_resources: BTreeMap::new(),
            semantic_identity_v1: None,
        };
        let mut bundle_ids = BTreeSet::new();
        let mut stable_agent_ids = BTreeSet::new();
        let mut default_agent_bundle: Option<&str> = None;
        for (bundle_index, bundle) in catalog.bundles.iter().enumerate() {
            if !bundle_ids.insert(bundle.identity().id.as_str()) {
                return Err(BundleError::DuplicateBundleId {
                    bundle_id: bundle.identity().id.clone(),
                });
            }
            if bundle.default_agent().is_some() {
                if let Some(first) = default_agent_bundle {
                    return Err(BundleError::DuplicateDefaultAgent {
                        first: first.to_string(),
                        second: bundle.identity().id.clone(),
                    });
                }
                default_agent_bundle = Some(bundle.identity().id.as_str());
            }
            for (agent_index, agent) in bundle.agents().iter().enumerate() {
                if !stable_agent_ids.insert(agent.id.as_str()) {
                    return Err(BundleError::DuplicateStableAgentId {
                        stable_id: agent.id.as_str().to_string(),
                    });
                }
                for reference in [
                    agent.id.as_str().to_string(),
                    format!("bundle:{}/agent/{}", bundle.identity().id, agent.id),
                ] {
                    if catalog
                        .agents
                        .insert(reference.clone(), (bundle_index, agent_index))
                        .is_some()
                    {
                        return Err(BundleError::NamespaceCollision {
                            bundle_id: bundle.identity().id.clone(),
                            name: reference,
                        });
                    }
                }
            }
            for kind in [
                ExportKind::Tool,
                ExportKind::Skill,
                ExportKind::Command,
                ExportKind::Mcp,
                ExportKind::Hook,
                ExportKind::Extension,
            ] {
                for (resource_index, resource) in bundle.resources(kind).iter().enumerate() {
                    let qualified = resource.stable_id.clone();
                    if catalog
                        .resources
                        .insert((kind, qualified.clone()), (bundle_index, resource_index))
                        .is_some()
                    {
                        return Err(BundleError::NamespaceCollision {
                            bundle_id: bundle.identity().id.clone(),
                            name: qualified,
                        });
                    }
                    for name in std::iter::once(resource.local_id.as_str())
                        .chain(resource.aliases.iter().map(String::as_str))
                    {
                        let key = (bundle.identity().id.clone(), kind, name.to_string());
                        if catalog
                            .local_resources
                            .insert(key, resource.stable_id.clone())
                            .is_some()
                        {
                            return Err(BundleError::AliasCollision {
                                bundle_id: bundle.identity().id.clone(),
                                name: name.to_string(),
                            });
                        }
                    }
                }
            }
            for hook in bundle.hooks() {
                validate_bundle_hook_local_id(bundle, &hook.local_id)?;
            }
        }
        Ok(catalog)
    }

    /// Build a catalog from verified [`PreparedCatalog`]s and record semantic
    /// identity provenance from their prepared digests and payload kinds.
    pub fn from_verified_catalogs(catalogs: &[&PreparedCatalog]) -> Result<Self, BundleError> {
        Self::from_entries(catalogs.iter().map(|catalog| BundleCatalogEntry {
            bundle: Arc::clone(&catalog.bundle),
            verified: Some((catalog.digest.clone(), catalog.trust_tier)),
        }))
    }

    /// The entries of this catalog can be retained independently of its other bundles.
    pub fn entries(&self) -> impl Iterator<Item = BundleCatalogEntry> + '_ {
        self.bundles.iter().map(|bundle| BundleCatalogEntry {
            bundle: Arc::clone(bundle),
            verified: self.verified.get(&bundle.identity().id).cloned(),
        })
    }

    /// Index a selection of prepared entries and retain their verified provenance.
    ///
    /// # Errors
    /// Returns the same catalog validation errors as [Self::from_prepared].
    pub fn from_entries(
        entries: impl IntoIterator<Item = BundleCatalogEntry>,
    ) -> Result<Self, BundleError> {
        let entries = entries.into_iter().collect::<Vec<_>>();
        let mut catalog =
            Self::from_shared(entries.iter().map(|e| Arc::clone(&e.bundle)).collect())?;
        let mut records = Vec::new();
        for entry in &entries {
            let Some((digest, tier)) = &entry.verified else {
                continue;
            };
            let bundle = entry.bundle();
            let id = &bundle.identity().id;
            catalog.verified.insert(id.clone(), (digest.clone(), *tier));
            if *tier == TrustTier::Official {
                catalog.official.insert(id.clone());
            }
            if crate::grants_full_tool_plane_for_tier(bundle, *tier) {
                catalog.full_tool_plane.insert(id.clone());
            }
            records.push(encode_verified_catalog_record(bundle, digest, *tier)?);
        }
        if records.len() == entries.len() {
            records.sort();
            catalog.semantic_identity_v1 = Some(encode_semantic_identity_v1(&records)?);
        }
        Ok(catalog)
    }

    /// Whether the host verified official provenance for the bundle.
    #[must_use]
    pub fn is_official(&self, bundle_id: &str) -> bool {
        self.official.contains(bundle_id)
    }

    /// Whether the host granted this bundle access to the full Harness plane.
    #[must_use]
    pub fn grants_full_tool_plane(&self, bundle_id: &str) -> bool {
        self.full_tool_plane.contains(bundle_id)
    }

    /// Domain-separated semantic identity bytes when built from verified catalogs.
    #[must_use]
    pub fn semantic_identity_v1(&self) -> Option<&[u8]> {
        self.semantic_identity_v1.as_deref()
    }

    /// All prepared installable payloads held by this catalog.
    #[must_use]
    pub fn bundles(&self) -> &[Arc<Bundle>] {
        &self.bundles
    }

    /// Resolve an Agent by stable id or `bundle:{id}/agent/{id}` reference.
    #[must_use]
    pub fn resolve_agent(&self, reference: &str) -> Option<&PreparedAgent> {
        self.resolve_agent_entry(reference).map(|(_, agent)| agent)
    }

    /// Like [`Self::resolve_agent`], also returning the owning bundle id.
    #[must_use]
    pub fn resolve_agent_entry(&self, reference: &str) -> Option<(&str, &PreparedAgent)> {
        let (bundle_index, agent_index) = *self.agents.get(reference)?;
        let bundle = self.bundles.get(bundle_index)?;
        Some((
            bundle.identity().id.as_str(),
            bundle.agents().get(agent_index)?,
        ))
    }

    /// All prepared resources of `kind` for `bundle_id`, if that bundle exists.
    #[must_use]
    pub fn bundle_resources(
        &self,
        bundle_id: &str,
        kind: ExportKind,
    ) -> Option<&[PreparedResource]> {
        self.bundles
            .iter()
            .find(|bundle| bundle.identity().id == bundle_id)
            .map(|bundle| bundle.resources(kind))
    }

    /// Resolve a resource by local id, alias, or qualified `bundle:…` name.
    pub fn resolve_resource(
        &self,
        bundle_id: &str,
        kind: ExportKind,
        reference: &str,
    ) -> Result<&PreparedResource, BundleError> {
        self.resolve_resource_entry(bundle_id, kind, reference)
            .map(|(_, resource)| resource)
    }

    /// Like [`Self::resolve_resource`], also returning the owning bundle id string.
    pub fn resolve_resource_entry(
        &self,
        bundle_id: &str,
        kind: ExportKind,
        reference: &str,
    ) -> Result<(&str, &PreparedResource), BundleError> {
        let qualified = if reference.starts_with("bundle:") {
            reference
        } else {
            let Some(qualified) =
                self.local_resources
                    .get(&(bundle_id.to_string(), kind, reference.to_string()))
            else {
                return Err(unknown_resource(bundle_id, kind, reference));
            };
            qualified
        };
        let Some((bundle_index, resource_index)) =
            self.resources.get(&(kind, qualified.to_string()))
        else {
            return Err(unknown_resource(bundle_id, kind, reference));
        };
        let owner = self
            .bundles
            .get(*bundle_index)
            .ok_or_else(|| unknown_resource(bundle_id, kind, reference))?;
        let resource = owner
            .resources(kind)
            .get(*resource_index)
            .ok_or_else(|| unknown_resource(bundle_id, kind, reference))?;
        Ok((owner.identity().id.as_str(), resource))
    }
}

fn unknown_resource(bundle_id: &str, kind: ExportKind, reference: &str) -> BundleError {
    BundleError::UnknownResourceReference {
        bundle_id: bundle_id.to_string(),
        kind: kind.as_str().to_string(),
        reference: reference.to_string(),
    }
}

fn encode_verified_catalog_record(
    bundle: &Bundle,
    digest: &str,
    tier: TrustTier,
) -> Result<Vec<u8>, BundleError> {
    let mut record = Vec::new();
    append_bytes(&mut record, digest.as_bytes())?;
    append_count(&mut record, 1)?;
    append_bytes(&mut record, bundle.kind().as_str().as_bytes())?;
    append_bytes(&mut record, bundle.identity().id.as_bytes())?;
    append_bytes(&mut record, bundle.identity().version.as_bytes())?;
    append_bytes(&mut record, bundle.identity().publisher.as_bytes())?;
    append_bytes(&mut record, bundle.digest().as_bytes())?;
    record.push(u8::from(tier == TrustTier::Official));
    Ok(record)
}

fn encode_semantic_identity_v1(records: &[Vec<u8>]) -> Result<Vec<u8>, BundleError> {
    let mut identity = Vec::new();
    append_bytes(&mut identity, SEMANTIC_IDENTITY_DOMAIN_V1)?;
    append_count(&mut identity, records.len())?;
    for record in records {
        append_bytes(&mut identity, record)?;
    }
    Ok(identity)
}

fn append_count(bytes: &mut Vec<u8>, count: usize) -> Result<(), BundleError> {
    let count = u64::try_from(count).map_err(|_| BundleError::PreparedEncode {
        detail: "semantic identity count exceeds u64".to_string(),
    })?;
    bytes.extend_from_slice(&count.to_be_bytes());
    Ok(())
}

fn append_bytes(bytes: &mut Vec<u8>, value: &[u8]) -> Result<(), BundleError> {
    let length = u64::try_from(value.len()).map_err(|_| BundleError::PreparedEncode {
        detail: "semantic identity field length exceeds u64".to_string(),
    })?;
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(value);
    Ok(())
}
