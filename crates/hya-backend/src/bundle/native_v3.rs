//! Manifest-level compatibility metadata for Native ABI v3.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::bundle::{
    Bundle, BundleError, PreparedResource, PreparedRuntimeKind, validation::digest_bytes,
};

const METADATA_ID: &str = ".hya-native-v3";
const METADATA_PATH: &str = ".hya-native-v3.json";

/// Encoding declared by a native v3 runtime.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeV3Encoding {
    /// Binary Protobuf.
    Protobuf,
    /// Protobuf JSON mapping.
    Protojson,
}

/// A wire interface and its minimum supported revision.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NativeV3Interface {
    /// Numeric ID in the v3 dispatch table.
    pub interface_id: u32,
    /// Minimum acceptable revision, starting at one.
    pub min_revision: u32,
}

/// Compatibility information shared by source manifests, prepared bundles and registry v2.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NativeV3Metadata {
    /// Preferred encoding when explicitly declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<NativeV3Encoding>,
    /// Interfaces the host must support.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_interfaces: Vec<NativeV3Interface>,
    /// Interfaces the bundle can use if available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_interfaces: Vec<NativeV3Interface>,
}

impl NativeV3Metadata {
    /// Whether the source provided any compatibility metadata.
    pub fn is_empty(&self) -> bool {
        self.encoding.is_none()
            && self.required_interfaces.is_empty()
            && self.optional_interfaces.is_empty()
    }

    /// Validate the declaration independently of the current host.
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut seen = BTreeSet::new();
        for requirement in self
            .required_interfaces
            .iter()
            .chain(&self.optional_interfaces)
        {
            if requirement.interface_id == 0 || requirement.min_revision == 0 {
                return Err("interface IDs and minimum revisions must be positive");
            }
            if !seen.insert(requirement.interface_id) {
                return Err("an interface may only be declared once");
            }
        }
        Ok(())
    }

    /// Check required interfaces against an advertised host dispatch table.
    pub fn check_host(
        &self,
        revisions: &[(&str, u32, u32)],
    ) -> Result<(), MissingNativeV3Interface> {
        for &requirement in &self.required_interfaces {
            let advertised = revisions
                .iter()
                .find(|(_, id, _)| *id == requirement.interface_id);
            if advertised.is_none_or(|(_, _, revision)| *revision < requirement.min_revision) {
                return Err(MissingNativeV3Interface {
                    requirement,
                    available_revision: advertised.map(|(_, _, revision)| *revision),
                    interface_name: advertised.map(|(name, _, _)| (*name).to_owned()),
                });
            }
        }
        Ok(())
    }
}

/// A required interface is missing or its revision is too old.
#[derive(Debug, thiserror::Error)]
pub struct MissingNativeV3Interface {
    /// Required interface.
    pub requirement: NativeV3Interface,
    /// Known qualified interface name.
    pub interface_name: Option<String>,
    /// Host revision if it implements this interface.
    pub available_revision: Option<u32>,
}

impl std::fmt::Display for MissingNativeV3Interface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let NativeV3Interface {
            interface_id,
            min_revision,
        } = self.requirement;
        match (&self.interface_name, self.available_revision) {
            (Some(name), Some(available)) => write!(
                f,
                "ABI v3 requires interface {name} revision {min_revision} (ID {interface_id}, host revision: {available})"
            ),
            _ => write!(
                f,
                "ABI v3 requires interface ID {interface_id} revision {min_revision} (unknown to this host)"
            ),
        }
    }
}

/// Whether a resource carries prepared-only v3 metadata.
pub(crate) fn is_native_v3_metadata(resource: &PreparedResource) -> bool {
    resource.local_id == METADATA_ID
}

/// Encode metadata as a prepared-only resource so it survives the frozen Bundle
/// ABI and is covered by both the content and bundle digests.
#[doc(hidden)]
pub fn prepare_native_v3_metadata(
    bundle: &str,
    metadata: &NativeV3Metadata,
) -> Result<PreparedResource, BundleError> {
    let content = serde_json::to_string(metadata).map_err(|error| BundleError::PreparedEncode {
        detail: error.to_string(),
    })?;
    Ok(PreparedResource {
        local_id: METADATA_ID.into(),
        stable_id: format!("bundle:{bundle}/extension/{METADATA_ID}"),
        source_path: METADATA_PATH.into(),
        digest: digest_bytes(content.as_bytes()),
        content,
        binary_base64: None,
        aliases: vec![],
        overrides: None,
    })
}

/// Read the v3 compatibility declaration from a prepared bundle.
pub fn native_v3_metadata(bundle: &Bundle) -> Result<Option<NativeV3Metadata>, BundleError> {
    let Some(resource) = bundle
        .extensions()
        .iter()
        .find(|r| is_native_v3_metadata(r))
    else {
        return Ok(None);
    };
    if resource.source_path != METADATA_PATH
        || resource.binary_base64.is_some()
        || !resource.aliases.is_empty()
        || !bundle
            .runtime()
            .is_some_and(|rt| rt.kind == PreparedRuntimeKind::Native && rt.abi_version == Some(3))
    {
        return Err(BundleError::NonCanonicalPreparedCatalog);
    }
    let metadata: NativeV3Metadata =
        serde_json::from_str(&resource.content).map_err(|error| BundleError::PreparedDecode {
            detail: error.to_string(),
        })?;
    metadata
        .validate()
        .map_err(|detail| BundleError::PreparedDecode {
            detail: detail.into(),
        })?;
    Ok(Some(metadata))
}
