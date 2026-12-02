//! Static registry wire documents. The v1 decoder is deprecated and remains strict.

// Both protocols share the catalog fields below. Only v2 accepts extensions.
macro_rules! registry_schema {
    ([$($strict:tt)*], [$($artifact_v2:tt)*], [$($source_v2:tt)*]) => {
        use serde::{Deserialize, Serialize};

        /// Discovery document and endpoint templates.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryDiscovery {
            /// Discovery protocol version.
            pub protocol_version: u32,
            /// Name.
            pub name: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Display name.
            pub display_name: Option<String>,
            /// Index url.
            pub index_url: String,
            /// Manifest URL with {publisher}/{name} or {id} placeholders.
            pub bundle_url_template: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Profile URL with a {name} placeholder.
            pub profile_url_template: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// ABI snapshot URL with an {abi_digest} placeholder.
            pub abi_url_template: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Advisories url.
            pub advisories_url: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Search api url.
            pub search_api_url: Option<String>,
        }

        /// Searchable registry catalog.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryIndex {
            /// Document schema version.
            pub schema_version: u32,
            /// Generated at.
            pub generated_at: String,
            /// Profiles.
            pub profiles: Vec<String>,
            /// Bundles included in this document.
            pub bundles: Vec<RegistryIndexEntry>,
        }

        /// Search metadata for one bundle.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryIndexEntry {
            /// Qualified bundle ID.
            pub id: String,
            /// Publisher.
            pub publisher: String,
            /// Name.
            pub name: String,
            /// Summary.
            pub summary: String,
            /// Runtime kind declared by the registry.
            pub runtime_kind: String,
            /// Has tui.
            pub has_tui: bool,
            /// Publisher-declared trust tier.
            pub trust_tier: String,
            /// Capabilities.
            pub capabilities: Vec<String>,
            /// Latest version.
            pub latest_version: String,
            /// Tags.
            pub tags: Vec<String>,
            /// Supported targets.
            pub supported_targets: Vec<String>,
            /// Supports source build.
            pub supports_source_build: bool,
        }

        /// Published releases of one qualified bundle.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryBundleManifest {
            /// Document schema version.
            pub schema_version: u32,
            /// Qualified bundle ID.
            pub id: String,
            /// Publisher.
            pub publisher: String,
            /// Publisher-declared trust tier.
            pub trust_tier: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Homepage.
            pub homepage: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Overview url.
            pub overview_url: Option<String>,
            /// Versions.
            pub versions: Vec<RegistryBundleVersion>,
        }

        /// One published release and its dependencies.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryBundleVersion {
            /// Version.
            pub version: String,
            /// Published at.
            pub published_at: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Optional SemVer requirement on the Hya host.
            pub hya_version_req: Option<String>,
            /// Required bundle IDs, optionally pinned with @version.
            pub requires: Vec<String>,
            /// Runtime kind declared by the registry.
            pub runtime_kind: String,
            /// Published archives for this release.
            pub artifacts: Vec<RegistryArtifact>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Optional pinned source-build recipe.
            pub source: Option<RegistrySourceRecipe>,
        }

        /// A downloadable archive and its integrity metadata.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryArtifact {
            $($artifact_v2)*
            /// Rust target triple or `any` for a portable artifact.
            pub target: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Abi version.
            pub abi_version: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Abi digest.
            pub abi_digest: Option<String>,
            /// Filename.
            pub filename: String,
            /// Download url.
            pub download_url: String,
            /// Hexadecimal SHA-256 of the exact archive bytes.
            pub sha256: String,
            /// Size bytes.
            pub size_bytes: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// URL of the detached Sigstore verification bundle.
            pub sigstore_bundle_url: Option<String>,
        }

        /// Pinned source metadata for a separate build workflow.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistrySourceRecipe {
            $($source_v2)*
            /// Git url.
            pub git_url: String,
            /// Commit.
            pub commit: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Subdir.
            pub subdir: Option<String>,
            /// Crate dir.
            pub crate_dir: String,
            /// Abi version.
            pub abi_version: u32,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Compatible abi sdk.
            pub compatible_abi_sdk: Option<String>,
        }

        /// A named collection of bundle specifications.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryProfile {
            /// Document schema version.
            pub schema_version: u32,
            /// Name.
            pub name: String,
            /// Version.
            pub version: String,
            /// Description.
            pub description: String,
            /// Bundles included in this document.
            pub bundles: Vec<String>,
        }

        /// Published build identity for an ABI digest.
        #[derive(Clone, Debug, Deserialize, Serialize)]
        $($strict)*
        pub struct RegistryAbiSnapshot {
            /// Document schema version.
            pub schema_version: u32,
            /// Abi version.
            pub abi_version: u32,
            /// Abi digest.
            pub abi_digest: String,
            /// Abi id.
            pub abi_id: String,
            /// Rust target triple or `any` for a portable artifact.
            pub target: String,
            /// Rustc.
            pub rustc: String,
            /// Hya versions.
            pub hya_versions: Vec<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Abi sdk url.
            pub abi_sdk_url: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// SHA-256 of the exact ABI SDK archive.
            pub abi_sdk_sha256: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            /// Cargo lock sha256.
            pub cargo_lock_sha256: Option<String>,
        }

    };
}

pub(super) mod v1 {
    registry_schema!([#[serde(deny_unknown_fields)]], [], []);
}

registry_schema!([], [
    /// Native ABI major in Registry v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_major: Option<u32>,
    /// Compatibility metadata for an ABI v3 artifact.
    #[serde(default, flatten)]
    pub native_v3: hya_bundle::NativeV3Metadata,
], [
    /// Compatibility metadata for an ABI v3 source release.
    #[serde(default, flatten)]
    pub native_v3: hya_bundle::NativeV3Metadata,
]);

impl RegistryArtifact {
    /// Native ABI major, with the legacy v1 field supported during deprecation.
    pub fn major(&self) -> Option<u32> {
        self.abi_major.or(self.abi_version)
    }
}
