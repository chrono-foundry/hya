use super::*;

/// Retains only the catalog entries and source owners selected for the bundle
/// plane. Catalog-only bundles already carry their prepared content digest.
#[derive(Default)]
pub(crate) struct BundleSelection(BTreeMap<String, SelectedBundle>);

struct SelectedBundle {
    entry: crate::bundle::BundleCatalogEntry,
    source: Option<RuntimeSource>,
    project_dir: Option<PathBuf>,
}

impl SelectedBundle {
    fn matches(&self, source: Option<&RuntimeSource>, digest: &str) -> bool {
        match (&self.source, source) {
            (Some(old), Some(current)) => old.declaration_digest == current.declaration_digest,
            (None, None) => self.entry.bundle().digest() == digest,
            _ => false,
        }
    }

    fn allowed_in(&self, binding: &TurnBinding) -> bool {
        self.project_dir.as_ref().is_none_or(|directory| {
            binding
                .scope()
                .project_roots()
                .iter()
                .any(|root| directory.starts_with(root))
                && binding
                    .trusted_skill_roots()
                    .is_none_or(|roots| roots.iter().any(|root| directory.starts_with(root)))
        })
    }
}

impl BundleSelection {
    pub(crate) fn retains_hook(&self, hook: &Arc<dyn crate::engine::hooks::NativeHook>) -> bool {
        self.0
            .values()
            .filter_map(|bundle| bundle.source.as_ref())
            .any(|source| {
                source
                    .hooks
                    .iter()
                    .any(|entry| Arc::ptr_eq(entry.hook(), hook))
            })
    }

    fn matches<'a>(
        &self,
        catalog: &BundleCatalog,
        source: impl Fn(&str) -> Option<&'a RuntimeSource>,
        stateless_only: bool,
    ) -> bool {
        let mut remaining = self.0.len();
        for bundle in catalog.bundles() {
            let id = &bundle.identity().id;
            let source = source(id);
            if stateless_only && source.is_some_and(RuntimeSource::is_stateful) {
                remaining -= usize::from(self.0.contains_key(id));
                continue;
            }
            if !self
                .0
                .get(id)
                .is_some_and(|bundle_entry| bundle_entry.matches(source, bundle.digest()))
            {
                return false;
            }
            remaining -= 1;
        }
        remaining == 0
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum BundleSourceIdentity {
    Runtime([u8; 32]),
    Prepared(String),
}

impl TurnBinding {
    pub(crate) fn bundle_selection(&self, stateless_only: bool) -> BundleSelection {
        BundleSelection(
            self.bundle_catalog()
                .entries()
                .filter_map(|entry| {
                    let id = entry.bundle().identity().id.clone();
                    let source = self.snapshot.sources.get(&RuntimeSourceId::bundle(&id));
                    if stateless_only && source.is_some_and(RuntimeSource::is_stateful) {
                        return None;
                    }
                    let project_dir = self.project_bundle_dirs().get(&id).cloned();
                    Some((
                        id,
                        SelectedBundle {
                            entry,
                            source: source.cloned(),
                            project_dir,
                        },
                    ))
                })
                .collect(),
        )
    }

    pub(crate) fn sidecar_source_identity(
        &self,
        agent: &str,
    ) -> Option<(String, BundleSourceIdentity)> {
        let definition = self.resolve_agent(agent)?;
        let id = definition.origin.bundle_id()?;
        let identity = if let Some(source) = self.snapshot.sources.get(&RuntimeSourceId::bundle(id))
        {
            BundleSourceIdentity::Runtime(source.declaration_digest)
        } else {
            let bundle = self
                .bundle_catalog()
                .bundles()
                .iter()
                .find(|bundle| bundle.identity().id == id)?;
            BundleSourceIdentity::Prepared(bundle.digest().to_owned())
        };
        Some((id.to_owned(), identity))
    }
}

impl RuntimeRegistry {
    pub(crate) fn bundles_outdated(&self, key: &ScopeKey, pin: &BundleSelection) -> bool {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = scopes.get(key).filter(|entry| !entry.inherits_base_catalog) {
            return !pin.matches(
                entry.overlay.catalog.bundles(),
                |id| {
                    entry
                        .overlay
                        .bundle_sources
                        .iter()
                        .find(|source| source.id.configured_id() == id)
                },
                true,
            );
        }
        let base = self.active();
        !pin.matches(
            base.catalog.bundles(),
            |id| base.sources.get(&RuntimeSourceId::bundle(id)),
            true,
        )
    }

    /// Overlay the retained bundle plane on a current binding. During a turn
    /// all admitted bundles stay in place. Between turns, stateful bundles
    /// always come from the current publication.
    pub(crate) fn bind_bundle_selection(
        &self,
        mut binding: TurnBinding,
        selection: &BundleSelection,
        stateless_only: bool,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        let current = &binding.snapshot;
        let source = |id: &str| current.sources.get(&RuntimeSourceId::bundle(id));
        let keep_current =
            |id: &str| stateless_only && source(id).is_some_and(RuntimeSource::is_stateful);
        if selection.matches(current.catalog.bundles(), source, stateless_only)
            && selection.0.iter().all(|(id, entry)| {
                entry.allowed_in(&binding)
                    && (keep_current(id)
                        || entry.source.as_ref().is_none_or(|retained| {
                            source(id).is_some_and(|now| Arc::ptr_eq(&retained.owner, &now.owner))
                        }))
            })
        {
            return Ok(binding);
        }
        let selected = selection
            .0
            .iter()
            .filter(|(id, entry)| !keep_current(id) && entry.allowed_in(&binding))
            .map(|(id, entry)| (id.as_str(), entry))
            .collect::<BTreeMap<_, _>>();
        let current_entries = current.catalog.bundles().entries();
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for entry in current_entries {
            let id = &entry.bundle().identity().id;
            if keep_current(id) {
                entries.push(entry);
            } else if let Some((id, retained)) = selected.get_key_value(id.as_str()) {
                // Keep the current entry when it describes the same source;
                // its provenance may have been updated by the current publication.
                let source = current.sources.get(&RuntimeSourceId::bundle(*id));
                entries.push(if retained.matches(source, entry.bundle().digest()) {
                    entry
                } else {
                    retained.entry.clone().restrict_trust(&entry)
                });
                seen.insert(*id);
            }
        }
        entries.extend(
            selected
                .iter()
                .filter(|(id, _)| !seen.contains(*id))
                .map(|(_, entry)| entry.entry.clone()),
        );
        let catalog = BundleCatalog::from_entries(entries)
            .and_then(|catalog| AgentCatalog::new(Arc::new(catalog)))
            .map_err(|error| {
                RuntimeRefreshError::InvalidCandidate(format!("selected session bundles: {error}"))
            })?;
        let mut candidate = RuntimeCandidate::from_snapshot(current);
        candidate.replace_catalog(Arc::new(catalog));
        let removed = current
            .sources
            .keys()
            .filter(|id| {
                id.kind() == RuntimeSourceKind::Bundle && !keep_current(id.configured_id())
            })
            .cloned()
            .collect();
        candidate.remove_sources(&removed);
        candidate.upsert_sources(
            selected
                .values()
                .filter_map(|entry| entry.source.clone())
                .collect(),
        )?;
        self.compose_binding(&mut binding, candidate)?;
        Ok(binding)
    }
}
