//! Prepared installable-bundle catalog model, archive verification, and runtime decoding.
//!
//! Source manifest parsing and preparation live in [`prepare`]. Runtime callers
//! decode immutable pre-prepared data via [`PreparedCatalog::decode`] or
//! [`read_public_package`].

use serde::{Deserialize, Serialize};

mod catalog;
mod catalog_document;
mod chat_params;
mod cli_validation;
mod error;
mod native_v3;
mod package;
pub mod prepare;
mod prepared;
mod prerequisites;
mod selection;
mod source;

pub use catalog::{BundleCatalog, BundleCatalogEntry};
pub use catalog_document::{PreparedBundleIndex, PreparedCatalog};
pub use chat_params::ChatParamsScope;
pub use cli_validation::{
    RESERVED_LONG_FLAGS, RESERVED_SHORT_FLAGS, is_reserved_long_flag, is_reserved_short_flag,
};
pub use error::BundleError;
pub use hya_native_v3_wire::domain::bundle::*;
pub use native_v3::{
    MissingNativeV3Interface, NativeV3Encoding, NativeV3Interface, NativeV3Metadata,
    native_v3_metadata, prepare_native_v3_metadata,
};
pub use package::{
    PREPARED_ARCHIVE_ENTRY, PUBLIC_PACKAGE_MAX_BYTES, PackageFormat, closure_paths,
    detect_package_format, inspect_public_package, inspect_public_package_prepared_only,
    read_public_package,
};
pub use prerequisites::missing_prerequisites;
pub use selection::{
    BUILTIN_BUNDLE_PRESETS, BUILTIN_BUNDLES_ENV, BuiltinBundleProfile, BuiltinBundleSelection,
};
pub use source::{BundleSource, SourceFile};

/// Shared prepared-level validation primitives used by both runtime decoding
/// and build-time preparation (`crate::bundle::prepare`).
#[doc(hidden)]
pub mod validation {
    pub use crate::bundle::cli_validation::validate_cli;
    pub use crate::bundle::prepared::{
        PREPARED_FORMAT_VERSION, RESERVED_OVERRIDE_TOOLS, digest_bytes, is_bundle_identity,
        is_strictly_sorted, native_v3_hooks, normalize_js_entry, normalize_source_path,
        resource_order, set_bundle_digest, validate_apis, validate_hook_local_id,
        validate_identity, validate_override_target, validate_overrides, validate_permission_modes,
        validate_process, validate_relations, validate_resource_views, validate_schemas,
        validate_tui,
    };
}

/// Origin-based trust tier for a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustTier {
    /// Artifact verified against the official Sigstore identity policy.
    Official,
    /// Artifact verified under a downstream policy outside the official tier.
    Verified,
    /// Artifact trusted locally.
    Local,
}

impl TrustTier {
    /// Whether this tier is eligible for the full tool plane.
    pub const fn allows_full_tool_plane(self) -> bool {
        matches!(self, Self::Official)
    }
}

/// Whether a bundle requests the full Harness plane and has verified provenance for it.
#[must_use]
pub fn grants_full_tool_plane_for_tier(bundle: &Bundle, tier: TrustTier) -> bool {
    bundle.tool_plane() == crate::bundle::BundleToolPlane::Full && tier.allows_full_tool_plane()
}

/// Copy of `bundle` whose resources omit their Base64 native payloads.
///
/// For catalog readers that need declarations and digests, not the embedded
/// executables: one copy of a default-profile bundle would otherwise carry
/// megabytes of library bytes per call.
#[must_use]
pub fn without_binary_payloads(bundle: &Bundle) -> Bundle {
    let Bundle {
        format_version,
        identity,
        check,
        namespace,
        overrides,
        requires,
        default_agent,
        tool_plane,
        digest,
        agents,
        tools,
        skills,
        commands,
        mcp,
        hooks,
        extensions,
        tui,
        schemas,
        process,
        runtime,
        apis,
        permission_modes,
        cli,
    } = bundle;
    let strip = |resources: &[PreparedResource]| {
        resources
            .iter()
            .map(|resource| {
                let PreparedResource {
                    local_id,
                    stable_id,
                    source_path,
                    digest,
                    content,
                    binary_base64: _,
                    aliases,
                    overrides,
                } = resource;
                PreparedResource {
                    local_id: local_id.clone(),
                    stable_id: stable_id.clone(),
                    source_path: source_path.clone(),
                    digest: digest.clone(),
                    content: content.clone(),
                    binary_base64: None,
                    aliases: aliases.clone(),
                    overrides: overrides.clone(),
                }
            })
            .collect()
    };
    Bundle {
        format_version: *format_version,
        identity: identity.clone(),
        check: check.clone(),
        namespace: namespace.clone(),
        overrides: overrides.clone(),
        requires: requires.clone(),
        default_agent: default_agent.clone(),
        tool_plane: *tool_plane,
        digest: digest.clone(),
        agents: agents.clone(),
        tools: strip(tools),
        skills: strip(skills),
        commands: strip(commands),
        mcp: strip(mcp),
        hooks: strip(hooks),
        extensions: strip(extensions),
        tui: tui.clone(),
        schemas: schemas.clone(),
        process: process.clone(),
        runtime: runtime.clone(),
        apis: apis.clone(),
        permission_modes: permission_modes.clone(),
        cli: cli.clone(),
    }
}

/// Copy of `bundle` whose native runtime library resource omits its Base64
/// payload while keeping `runtime.library`, `runtime.native_artifact.library_sha256`,
/// and the extension resource's `source_path` and `digest` intact.
///
/// Non-native binary resources (e.g. executable helpers materialized by process
/// bundles) are left untouched.
#[must_use]
pub fn without_native_library_payload(bundle: &Bundle) -> Bundle {
    let native_library = bundle
        .runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
        .and_then(|rt| rt.library.as_deref());
    let Some(library_path) = native_library else {
        return bundle.clone();
    };
    let Bundle {
        format_version,
        identity,
        check,
        namespace,
        overrides,
        requires,
        default_agent,
        tool_plane,
        digest,
        agents,
        tools,
        skills,
        commands,
        mcp,
        hooks,
        extensions,
        tui,
        schemas,
        process,
        runtime,
        apis,
        permission_modes,
        cli,
    } = bundle;
    let extensions = extensions
        .iter()
        .map(|resource| {
            if resource.source_path == library_path {
                PreparedResource {
                    local_id: resource.local_id.clone(),
                    stable_id: resource.stable_id.clone(),
                    source_path: resource.source_path.clone(),
                    digest: resource.digest.clone(),
                    content: resource.content.clone(),
                    binary_base64: None,
                    aliases: resource.aliases.clone(),
                    overrides: resource.overrides.clone(),
                }
            } else {
                resource.clone()
            }
        })
        .collect();
    Bundle {
        format_version: *format_version,
        identity: identity.clone(),
        check: check.clone(),
        namespace: namespace.clone(),
        overrides: overrides.clone(),
        requires: requires.clone(),
        default_agent: default_agent.clone(),
        tool_plane: *tool_plane,
        digest: digest.clone(),
        agents: agents.clone(),
        tools: tools.clone(),
        skills: skills.clone(),
        commands: commands.clone(),
        mcp: mcp.clone(),
        hooks: hooks.clone(),
        extensions,
        tui: tui.clone(),
        schemas: schemas.clone(),
        process: process.clone(),
        runtime: runtime.clone(),
        apis: apis.clone(),
        permission_modes: permission_modes.clone(),
        cli: cli.clone(),
    }
}

/// Default directory for pre-extracted content-addressed native bundle libraries:
/// `$XDG_DATA_HOME/hya/bundles/native` (falling back to `.local/share/hya/bundles/native`).
#[must_use]
pub fn default_native_cache_dir() -> std::path::PathBuf {
    crate::version::paths::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from(".local/share/hya"))
        .join("bundles/native")
}

/// Content-addressed native library path (`<cache_dir>/<sha256_lower>.<DLL_EXTENSION>`).
///
/// Returns `None` if `library_sha256` is not a valid 64-character hexadecimal SHA-256 digest.
#[must_use]
pub fn native_library_path_in(
    cache_dir: &std::path::Path,
    library_sha256: &str,
) -> Option<std::path::PathBuf> {
    if library_sha256.len() != 64 || !library_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let lower = library_sha256.to_ascii_lowercase();
    Some(cache_dir.join(format!("{lower}.{}", std::env::consts::DLL_EXTENSION)))
}

/// Content-addressed native library path inside [`default_native_cache_dir`].
///
/// Returns `None` if `library_sha256` is not a valid 64-character hexadecimal SHA-256 digest.
#[must_use]
pub fn default_native_library_path(library_sha256: &str) -> Option<std::path::PathBuf> {
    native_library_path_in(&default_native_cache_dir(), library_sha256)
}

/// If `bundle` declares a native runtime (`runtime.kind: native`), return its
/// `(library_source_path, library_sha256_hex)`.
#[must_use]
pub fn native_library_identity(bundle: &Bundle) -> Option<(&str, &str)> {
    let runtime = bundle
        .runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)?;
    let library_path = runtime.library.as_deref()?;
    let sha256 = runtime
        .native_artifact
        .as_ref()
        .map(|artifact| artifact.library_sha256.as_str())
        .or_else(|| {
            bundle
                .extensions()
                .iter()
                .find(|resource| resource.source_path == library_path)
                .map(|resource| resource.digest.as_str())
        })?;
    Some((library_path, sha256))
}

/// Require an explicit, supported ABI major when preparing, installing or
/// activating a native bundle. Registry inventory can still decode older rows.
///
/// # Errors
/// The major is omitted, retired, or unsupported.
pub fn require_native_abi(bundle_id: &str, major: Option<u32>) -> Result<(), BundleError> {
    let detail = match major {
        Some(3) => return Ok(()),
        Some(major @ (1 | 2)) => format!(
            "native ABI {major} is retired; run `hya bundle upgrade --all -y` or port the bundle using docs/extend/native-abi-migration.md"
        ),
        Some(major) => format!("unsupported runtime.abi_version {major}; expected 3"),
        None => "native runtime requires explicit runtime.abi_version: 3; see docs/extend/native-abi-migration.md".into(),
    };
    Err(BundleError::InvalidManifest {
        source_name: bundle_id.to_owned(),
        detail,
    })
}
