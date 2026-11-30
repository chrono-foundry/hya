//! Prepared installable-bundle catalog model, archive verification, and runtime decoding.
//!
//! Source manifest parsing and authoring preparation live outside R1 in
//! `hya-bundle-prepare` (`bundle_tooling`). Runtime callers decode immutable
//! pre-prepared data via [`PreparedCatalog::decode`] or [`read_public_package`].

mod catalog;
mod catalog_document;
mod cli_validation;
mod error;
mod first_party;
mod hook;
mod package;
mod prepared;
mod prerequisites;
mod source;

pub use catalog::BundleCatalog;
pub use catalog_document::{PreparedBundleIndex, PreparedCatalog};
pub use error::BundleError;
pub use first_party::{
    BUILTIN_BUNDLE_PRESETS, BUILTIN_BUNDLES_ENV, BuiltinBundleEntry, BuiltinBundleProfile,
    BuiltinBundleSelection, BuiltinBundleStatus, BuiltinResolutionReport, FIRST_PARTY_BUNDLES,
    FIRST_PARTY_PREREQUISITES, FIRST_PARTY_SOURCE_ROOT_ENV, FirstPartySource, PRESET_BUNDLES,
    first_party_bundle, first_party_bundle_optional, first_party_package_name, first_party_source,
    first_party_source_directory, first_party_source_root, grants_full_tool_plane,
    grants_full_tool_plane_for_tier, is_trusted_first_party, load_first_party,
    resolve_first_party_bundles, resolve_first_party_bundles_with,
};
pub use hook::{
    IdentityReaderFn, SourcePreparerFn, has_source_preparer, prepare_source_via_hook,
    read_bundle_identity_via_hook, register_source_preparer,
};
pub use hya_proto::bundle::*;
pub use package::{
    PREPARED_ARCHIVE_ENTRY, PUBLIC_PACKAGE_MAX_BYTES, PackageFormat, closure_paths,
    detect_package_format, inspect_public_package, read_public_package,
};
pub use prerequisites::missing_prerequisites;
pub use source::{BundleSource, SourceFile};

/// Shared prepared-level validation primitives used by both runtime decoding
/// and build-time preparation (`hya-bundle-prepare`).
#[doc(hidden)]
pub mod validation {
    pub use crate::cli_validation::validate_cli;
    pub use crate::prepared::{
        PREPARED_FORMAT_VERSION, RESERVED_OVERRIDE_TOOLS, digest_bytes, is_bundle_identity,
        is_strictly_sorted, normalize_js_entry, normalize_source_path, resource_order,
        set_bundle_digest, validate_apis, validate_hook_local_id, validate_identity,
        validate_override_target, validate_overrides, validate_permission_modes, validate_process,
        validate_relations, validate_resource_views, validate_schemas, validate_tui,
    };
}
