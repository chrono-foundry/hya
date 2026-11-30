//! Read-only inventory of the trusted first-party presets loaded at runtime.

use hya_bundle::{
    BuiltinBundleSelection, BundleError, FIRST_PARTY_BUNDLES, PRESET_BUNDLES,
    first_party_bundle_optional,
};

/// Display metadata for one immutable trusted preset.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrustedPresetDescriptor {
    /// Stable preset identity.
    pub id: String,
    /// Prepared payload kind (`Plugin` or `Bundle`).
    pub kind: String,
    /// Preset payload version.
    pub version: String,
    /// Canonical prepared document digest.
    pub digest: String,
    /// Presets ship with the executable and cannot be mutated in place.
    pub immutable: bool,
    /// Presets do not participate in public install/uninstall lifecycle.
    pub installable: bool,
    /// Stable Agent ids exported by the preset.
    pub agent_ids: Vec<String>,
    /// Local ids of every declared resource and asset, sorted.
    pub resource_ids: Vec<String>,
}

/// Return trusted presets in first-party load order using
/// the active `config.toml` [`BuiltinBundleSelection`].
///
/// Disabled or missing built-in bundles are omitted cleanly without panicking.
///
/// # Errors
/// Returns a bundle integrity error if an enabled, present first-party bundle
/// fails to prepare or validate.
pub fn trusted_preset_inventory() -> Result<Vec<TrustedPresetDescriptor>, BundleError> {
    let selection = crate::config::configured_builtin_bundles().map_err(|error| {
        BundleError::InvalidManifest {
            source_name: "config.toml".to_string(),
            detail: error.to_string(),
        }
    })?;
    trusted_preset_inventory_for(&selection)
}

/// Return the [`PRESET_BUNDLES`] `selection` enables, in
/// [`FIRST_PARTY_BUNDLES`] order.
///
/// Disabled or missing built-in bundles are omitted cleanly without panicking.
///
/// # Errors
/// Returns a bundle integrity error if an enabled, present first-party bundle
/// fails to prepare or validate.
pub fn trusted_preset_inventory_for(
    selection: &BuiltinBundleSelection,
) -> Result<Vec<TrustedPresetDescriptor>, BundleError> {
    #[cfg(test)]
    hya_bundle_prepare::install_source_preparer();
    let mut presets = Vec::new();
    for &identity in FIRST_PARTY_BUNDLES {
        if !PRESET_BUNDLES.contains(&identity) || !selection.is_enabled(identity) {
            continue;
        }
        let Some(catalog) = first_party_bundle_optional(identity)? else {
            continue;
        };
        let [bundle] = catalog.bundles() else {
            return Err(BundleError::InvalidManifest {
                source_name: identity.to_string(),
                detail: "a trusted preset catalog holds exactly one bundle".to_string(),
            });
        };
        let mut resource_ids: Vec<String> = [
            bundle.tools(),
            bundle.skills(),
            bundle.commands(),
            bundle.mcp(),
            bundle.hooks(),
            bundle.extensions(),
        ]
        .into_iter()
        .flatten()
        .map(|resource| resource.local_id.clone())
        .collect();
        resource_ids.sort();
        resource_ids.dedup();
        presets.push(TrustedPresetDescriptor {
            id: bundle.identity().id.clone(),
            kind: bundle.kind().as_str().to_string(),
            version: bundle.identity().version.clone(),
            digest: catalog.digest().to_string(),
            immutable: true,
            installable: false,
            agent_ids: bundle
                .agents()
                .iter()
                .map(|agent| agent.id.as_str().to_string())
                .collect(),
            resource_ids,
        });
    }
    Ok(presets)
}
