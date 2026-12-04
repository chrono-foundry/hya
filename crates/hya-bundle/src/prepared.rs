//! Prepared-catalog decoding and runtime integrity verification.
//!
//! Source manifest parsing and authoring preparation live outside R1 in
//! `hya-bundle-prepare` (`bundle_tooling`). This module verifies already-prepared
//! canonical JSON catalogs and exposes the shared prepared-level invariant
//! validators used by both runtime decoding and build-time preparation.

use std::collections::BTreeSet;

use hya_proto::{AgentName, bundle::PreparedNativeArtifact};
use sha2::{Digest, Sha256};

use crate::error::BundleError;
use crate::{
    AgentRole, Bundle, PreparedAgent, PreparedApi, PreparedBundleApis, PreparedBundleIndex,
    PreparedBundlePermissionModes, PreparedBundleProcess, PreparedBundleSchemas, PreparedCatalog,
    PreparedJsRuntimeMode, PreparedNativeCapability, PreparedPermissionMode,
    PreparedProcessExtension, PreparedProcessKind, PreparedResource, PreparedRuntime,
    PreparedRuntimeKind, PreparedSchema, PreparedTuiExtension, SPAWN_ANY_AGENT,
};

/// Current canonical prepared-bundle JSON format version.
pub const PREPARED_FORMAT_VERSION: u32 = 5;

/// Kernel/core tools that cannot be overridden by any bundle (`todo` and `rewrite`).
pub const RESERVED_OVERRIDE_TOOLS: [&str; 2] = ["todo", "rewrite"];

/// Reserved internal handle schemes a manifest can never claim.
const INTERNAL_SCHEMES: [&str; 3] = ["artifact", "skill", "local"];

/// Maximum UTF-8 byte length of an endpoint id.
const MAX_API_ID_BYTES: usize = 64;

/// Maximum UTF-8 byte length of an endpoint description.
const MAX_API_DESCRIPTION_BYTES: usize = 1024;

/// Maximum number of endpoints one bundle may declare.
const MAX_APIS_PER_BUNDLE: usize = 64;

/// Maximum UTF-8 byte length of a permission mode id.
const MAX_PERMISSION_MODE_ID_BYTES: usize = 64;

/// Maximum UTF-8 byte length of a permission mode title.
const MAX_PERMISSION_MODE_TITLE_BYTES: usize = 128;

/// Maximum UTF-8 byte length of a permission mode description.
const MAX_PERMISSION_MODE_DESCRIPTION_BYTES: usize = 1024;

/// Maximum number of permission modes one bundle may declare.
const MAX_PERMISSION_MODES_PER_BUNDLE: usize = 16;

/// Built-in mode names a bundle may not reuse as a mode id.
const RESERVED_PERMISSION_MODE_IDS: [&str; 2] = ["manual", "yolo"];

impl PreparedCatalog {
    /// Bind archive-only build metadata to the prepared native library.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no native library with the supplied checksum
    /// or the updated catalog cannot be encoded.
    pub fn with_native_artifact(
        &self,
        artifact: PreparedNativeArtifact,
    ) -> Result<Self, BundleError> {
        let mut bundle = self.bundle.as_ref().clone();
        let runtime = bundle
            .runtime
            .as_mut()
            .ok_or(BundleError::NonCanonicalPreparedCatalog)?;
        runtime.native_artifact = Some(artifact);
        set_bundle_digest(&mut bundle)?;
        let bytes = serde_json::to_vec(&bundle).map_err(|error| BundleError::PreparedEncode {
            detail: error.to_string(),
        })?;
        Self::decode(&bytes, &digest_bytes(&bytes))
    }

    /// Decode canonical prepared bytes and verify catalog, payload, content,
    /// closure, and index integrity before publication.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an outer digest mismatch, unsupported prepared
    /// format, malformed payload, non-canonical vectors, or any integrity
    /// failure. Older prepared formats require reinstalling; no migration is performed.
    pub fn decode(bytes: &[u8], expected_digest: &str) -> Result<Self, BundleError> {
        let actual_digest = digest_bytes(bytes);
        if actual_digest != expected_digest {
            return Err(BundleError::PreparedDigestMismatch {
                expected: expected_digest.to_string(),
                actual: actual_digest,
            });
        }
        // Parse `Bundle` directly on the fast path so valid catalogs (which may
        // embed multi-megabyte native libraries) only parse JSON once. Only fall
        // back to the envelope `Format` check when `Bundle` fails to decode or
        // carries a different format version, preserving typed diagnostics for
        // older formats and removed top-level keys.
        let bundle: Bundle = match serde_json::from_slice::<Bundle>(bytes) {
            Ok(bundle) if bundle.format_version == PREPARED_FORMAT_VERSION => bundle,
            Ok(bundle) => {
                return Err(BundleError::UnsupportedPreparedFormat {
                    found: bundle.format_version,
                });
            }
            Err(decode_err) => {
                #[derive(serde::Deserialize)]
                struct Format {
                    format_version: u32,
                    #[serde(default)]
                    identity: Option<Named>,
                    // Written by builds before channel templates became assets.
                    #[serde(default, rename = "channels")]
                    removed_templates: Option<serde::de::IgnoredAny>,
                }
                #[derive(serde::Deserialize)]
                struct Named {
                    id: String,
                }
                if let Ok(format) = serde_json::from_slice::<Format>(bytes) {
                    if format.format_version != PREPARED_FORMAT_VERSION {
                        return Err(BundleError::UnsupportedPreparedFormat {
                            found: format.format_version,
                        });
                    }
                    if let (Some(_), Some(identity)) = (format.removed_templates, format.identity) {
                        return Err(BundleError::RemovedManifestKey {
                            source_name: identity.id,
                            key: "channels".to_string(),
                            guidance:
                                "reinstall the bundle from a source that lists each template as an \
                                       asset `channels/<id>.yaml` under `assets:`"
                                    .to_string(),
                        });
                    }
                }
                return Err(BundleError::PreparedDecode {
                    detail: decode_err.to_string(),
                });
            }
        };
        let document = catalog_from_bundle(bundle, bytes.to_vec(), expected_digest.to_string());
        for bundle in document.bundles() {
            if !prepared_bundle_is_canonical(bundle) {
                return Err(BundleError::NonCanonicalPreparedCatalog);
            }
            validate_prepared_content_digests(bundle)?;
            crate::native_v3_metadata(bundle)?;
            validate_relations(
                &bundle.identity().id,
                bundle.requires(),
                bundle.default_agent(),
                bundle.agents(),
            )?;
            if prepared_bundle_digest(bundle)? != bundle.digest() {
                return Err(BundleError::PreparedBundleDigestMismatch {
                    bundle_id: bundle.identity().id.clone(),
                });
            }
        }
        validate_prepared_references(document.bundles())?;
        validate_prepared_schema_rows(document.bundles(), &document.schemas)?;
        validate_prepared_process_rows(document.bundles(), &document.process_extensions)?;
        validate_native_binary_bindings(document.bundles(), &document.process_extensions)?;
        validate_prepared_api_rows(
            document.bundles(),
            &document.process_extensions,
            &document.apis,
        )?;
        validate_prepared_permission_mode_rows(
            document.bundles(),
            &document.process_extensions,
            &document.permission_modes,
        )?;
        Ok(document)
    }

    /// Construct a [`PreparedCatalog`] from a pre-verified manifest-only [`Bundle`]
    /// (typically produced by [`crate::without_native_library_payload`] and stored in
    /// the registry's verified fast-path cache).
    ///
    /// Preserves the original `prepared_digest` and verified `trust_tier` without
    /// re-decoding or hashing multi-megabyte embedded native libraries.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::UnsupportedPreparedFormat`] if `bundle.format_version`
    /// does not match [`PREPARED_FORMAT_VERSION`].
    pub fn from_verified_manifest_bundle(
        bundle: Bundle,
        prepared_digest: String,
        trust_tier: hya_bundle_trust::TrustTier,
    ) -> Result<Self, BundleError> {
        if bundle.format_version != PREPARED_FORMAT_VERSION {
            return Err(BundleError::UnsupportedPreparedFormat {
                found: bundle.format_version,
            });
        }
        let mut document = catalog_from_bundle(bundle, Vec::new(), prepared_digest);
        document.trust_tier = trust_tier;
        Ok(document)
    }

    /// Return a copy of this catalog without its embedded native library Base64
    /// payload or raw canonical JSON bytes, preserving [`Self::digest`] and trust tier.
    #[must_use]
    pub fn without_native_library_payload(&self) -> Self {
        let stripped = crate::without_native_library_payload(self.bundle.as_ref());
        let mut document = catalog_from_bundle(stripped, Vec::new(), self.digest.clone());
        document.trust_tier = self.trust_tier;
        document
    }
}

fn catalog_from_bundle(bundle: Bundle, bytes: Vec<u8>, digest: String) -> PreparedCatalog {
    let id = bundle.identity.id.clone();
    let schemas = if bundle.schemas.is_empty() {
        vec![]
    } else {
        vec![PreparedBundleSchemas {
            bundle_id: id.clone(),
            schemas: bundle.schemas.clone(),
        }]
    };
    let process_extensions = bundle
        .process
        .clone()
        .map(|process| PreparedBundleProcess {
            bundle_id: id.clone(),
            process,
        })
        .into_iter()
        .collect();
    let apis = if bundle.apis.is_empty() {
        vec![]
    } else {
        vec![PreparedBundleApis {
            bundle_id: id.clone(),
            apis: bundle.apis.clone(),
        }]
    };
    let permission_modes = if bundle.permission_modes.is_empty() {
        vec![]
    } else {
        vec![PreparedBundlePermissionModes {
            bundle_id: id,
            modes: bundle.permission_modes.clone(),
        }]
    };
    let index = build_index(std::slice::from_ref(&bundle));
    PreparedCatalog {
        trust_tier: hya_bundle_trust::TrustTier::Local,
        bundle: std::sync::Arc::new(bundle),
        index,
        schemas,
        process_extensions,
        apis,
        permission_modes,
        bytes,
        digest,
    }
}

fn prepared_bundle_is_canonical(bundle: &Bundle) -> bool {
    let common = validate_identity(&bundle.identity().id, &bundle.identity().version).is_ok()
        && resources_are_canonical(bundle, "tool", bundle.tools())
        && resources_are_canonical(bundle, "skill", bundle.skills())
        && resources_are_canonical(bundle, "command", bundle.commands())
        && resources_are_canonical(bundle, "mcp", bundle.mcp())
        && resources_are_canonical(bundle, "hook", bundle.hooks())
        && resources_are_canonical(bundle, "extension", bundle.extensions())
        && validate_prepared_runtime(bundle)
        && bundle.agents().iter().all(agent_is_canonical)
        && bundle.tui().is_none_or(|tui| {
            validate_tui(tui, bundle.extensions()).is_ok()
                && is_strictly_sorted(tui.permissions.iter().map(String::as_str))
        });
    if !common {
        return false;
    }
    bundle.format_version == PREPARED_FORMAT_VERSION
        && is_strictly_sorted(bundle.agents.iter().map(|agent| agent.id.as_str()))
        && is_strictly_sorted(bundle.requires.iter().map(String::as_str))
}

fn agent_is_canonical(agent: &PreparedAgent) -> bool {
    is_strictly_sorted(agent.can_spawn.iter().map(|target| target.as_str()))
        && is_strictly_sorted(agent.advertise.iter().map(String::as_str))
        && is_strictly_sorted(agent.hook_refs.iter().map(String::as_str))
        && is_strictly_sorted(agent.resource_view.allow.iter().map(String::as_str))
        && is_strictly_sorted(agent.resource_view.deny.iter().map(String::as_str))
}

fn validate_prepared_references(bundles: &[Bundle]) -> Result<(), BundleError> {
    let mut stable_agents = BTreeSet::new();
    let mut agent_references = BTreeSet::new();
    let mut resource_references = BTreeSet::new();
    let mut bundle_ids = BTreeSet::new();
    for bundle in bundles {
        if !bundle_ids.insert(bundle.identity().id.as_str()) {
            return Err(BundleError::DuplicateBundleId {
                bundle_id: bundle.identity().id.clone(),
            });
        }
        validate_overrides(&bundle.identity().id, bundle.overrides(), bundle.tools())?;
        for agent in bundle.agents() {
            if !stable_agents.insert(agent.id.as_str()) {
                return Err(BundleError::DuplicateStableAgentId {
                    stable_id: agent.id.as_str().to_string(),
                });
            }
            for reference in [
                agent.id.as_str().to_string(),
                format!("bundle:{}/agent/{}", bundle.identity().id, agent.id),
            ] {
                if !agent_references.insert(reference.clone()) {
                    return Err(BundleError::NamespaceCollision {
                        bundle_id: bundle.identity().id.clone(),
                        name: reference,
                    });
                }
            }
        }
        for resource in bundle
            .tools()
            .iter()
            .chain(bundle.skills())
            .chain(bundle.commands())
            .chain(bundle.mcp())
            .chain(bundle.hooks())
            .chain(bundle.extensions())
        {
            if !resource_references.insert(resource.stable_id.as_str()) {
                return Err(BundleError::NamespaceCollision {
                    bundle_id: bundle.identity().id.clone(),
                    name: resource.stable_id.clone(),
                });
            }
        }
        for hook in bundle.hooks() {
            validate_bundle_hook_local_id(bundle, &hook.local_id)?;
        }
        let local_resources = bundle
            .tools()
            .iter()
            .chain(bundle.skills())
            .chain(bundle.commands())
            .chain(bundle.mcp())
            .chain(bundle.hooks())
            .chain(bundle.extensions())
            .map(|resource| resource.stable_id.as_str())
            .collect::<BTreeSet<_>>();
        for agent in bundle.agents() {
            for reference in agent
                .resource_view
                .aliases
                .values()
                .chain(&agent.resource_view.allow)
                .chain(&agent.resource_view.deny)
            {
                validate_prepared_resource_reference(
                    &bundle.identity().id,
                    reference,
                    &local_resources,
                )?;
            }
            for reference in &agent.hook_refs {
                validate_prepared_resource_reference(
                    &bundle.identity().id,
                    reference,
                    &local_resources,
                )?;
                if !reference.contains("/hook/") {
                    return Err(BundleError::UnknownResourceReference {
                        bundle_id: bundle.identity().id.clone(),
                        kind: "hook".to_string(),
                        reference: reference.clone(),
                    });
                }
            }
            validate_resource_views(
                &bundle.identity().id,
                agent,
                bundle.tools(),
                bundle.skills(),
            )?;
        }
    }
    Ok(())
}

fn validate_prepared_resource_reference(
    bundle_id: &str,
    reference: &str,
    resources: &BTreeSet<&str>,
) -> Result<(), BundleError> {
    let harness_reference = ["tool", "skill", "mcp"]
        .iter()
        .any(|kind| reference.starts_with(&format!("harness:{kind}/")));
    if harness_reference || resources.contains(reference) {
        return Ok(());
    }
    Err(BundleError::UnknownResourceReference {
        bundle_id: bundle_id.to_string(),
        kind: "resource".to_string(),
        reference: reference.to_string(),
    })
}

/// Deterministic ordering for prepared resources (by `local_id`).
#[must_use]
pub fn resource_order(left: &PreparedResource, right: &PreparedResource) -> std::cmp::Ordering {
    left.local_id.cmp(&right.local_id)
}

fn resources_are_canonical(bundle: &Bundle, kind: &str, resources: &[PreparedResource]) -> bool {
    let mut names = BTreeSet::new();
    resources
        .windows(2)
        .all(|pair| resource_order(&pair[0], &pair[1]).is_lt())
        && resources.iter().all(|resource| {
            (resource.stable_id
                == format!(
                    "bundle:{}/{kind}/{}",
                    bundle.identity().id,
                    resource.local_id
                )
                || (kind == "extension"
                    && resource.binary_base64.is_some()
                    && resource.stable_id
                        == format!(
                            "bundle:{}/library/{}",
                            bundle.identity().id,
                            resource.local_id
                        )))
                && (kind == "tool" || resource.overrides.is_none())
                && is_strictly_sorted(resource.aliases.iter().map(String::as_str))
                && names.insert(resource.local_id.as_str())
                && resource
                    .aliases
                    .iter()
                    .all(|alias| names.insert(alias.as_str()))
        })
}

fn validate_prepared_content_digests(bundle: &Bundle) -> Result<(), BundleError> {
    for agent in bundle.agents() {
        validate_prepared_agent_content(&bundle.identity().id, agent)?;
    }
    for resource in bundle
        .tools()
        .iter()
        .chain(bundle.skills())
        .chain(bundle.commands())
        .chain(bundle.mcp())
        .chain(bundle.hooks())
        .chain(bundle.extensions())
    {
        if normalize_source_path(&bundle.identity().id, &resource.source_path).as_deref()
            != Ok(resource.source_path.as_str())
        {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        if resource.binary_base64.is_some() && !bundle.extensions().contains(resource) {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        // `source_bytes()` decodes with `base64::engine::general_purpose::STANDARD`,
        // which rejects non-canonical padding, non-zero trailing bits, whitespace,
        // and out-of-alphabet bytes, so a successful decode already guarantees
        // canonical standard base64 without re-encoding multi-megabyte binaries.
        let bytes = resource
            .source_bytes()
            .map_err(|_| BundleError::NonCanonicalPreparedCatalog)?;
        if resource.binary_base64.is_some() && !resource.content.is_empty() {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        if resource.digest != digest_bytes(&bytes) {
            return Err(BundleError::PreparedContentDigestMismatch {
                bundle_id: bundle.identity().id.clone(),
                source_path: resource.source_path.clone(),
            });
        }
    }
    Ok(())
}

fn validate_prepared_agent_content(
    bundle_id: &str,
    agent: &PreparedAgent,
) -> Result<(), BundleError> {
    match (
        agent.prompt.as_deref(),
        agent.prompt_source.as_deref(),
        agent.prompt_digest.as_deref(),
    ) {
        (Some(prompt), Some(source), Some(digest)) => {
            if normalize_source_path(bundle_id, source).as_deref() != Ok(source) {
                return Err(BundleError::NonCanonicalPreparedCatalog);
            }
            if digest != digest_bytes(prompt.as_bytes()) {
                return Err(BundleError::PreparedContentDigestMismatch {
                    bundle_id: bundle_id.to_string(),
                    source_path: source.to_string(),
                });
            }
        }
        (None, None, None) => {}
        _ => return Err(BundleError::NonCanonicalPreparedCatalog),
    }
    Ok(())
}

fn build_index(bundles: &[Bundle]) -> Vec<PreparedBundleIndex> {
    bundles
        .iter()
        .map(|bundle| PreparedBundleIndex {
            bundle_id: bundle.identity().id.clone(),
            version: bundle.identity().version.clone(),
            digest: bundle.digest().to_string(),
            agent_ids: bundle
                .agents()
                .iter()
                .map(|agent| agent.id.clone())
                .collect(),
        })
        .collect()
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Streaming serializer that wraps `serde_json::Serializer` and mirrors
/// `serde_json::Map::remove("digest")` (`IndexMap::swap_remove` under
/// `preserve_order`, which swaps the last top-level field into `"digest"`'s
/// slot) without building an intermediate `serde_json::Value` DOM or
/// allocating a serialized byte buffer for multi-megabyte `extensions`.
struct SwapRemoveDigestSerializer<'a, W: std::io::Write> {
    inner: &'a mut serde_json::Serializer<W>,
    swap_key: &'static str,
    swap_value: &'a serde_json::value::RawValue,
}

struct SwapRemoveDigestStruct<'a, S> {
    inner: S,
    swap_key: &'static str,
    swap_value: &'a serde_json::value::RawValue,
    saw_swap_key: bool,
    saw_field_after_swap: bool,
}

impl<S: serde::ser::SerializeStruct<Ok = (), Error = serde_json::Error>> serde::ser::SerializeStruct
    for SwapRemoveDigestStruct<'_, S>
{
    type Ok = ();
    type Error = serde_json::Error;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        if key == "digest" {
            return serde::ser::SerializeStruct::serialize_field(
                &mut self.inner,
                self.swap_key,
                self.swap_value,
            );
        }
        if key == self.swap_key {
            self.saw_swap_key = true;
            return Ok(());
        }
        if self.saw_swap_key {
            self.saw_field_after_swap = true;
        }
        serde::ser::SerializeStruct::serialize_field(&mut self.inner, key, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        if !self.saw_swap_key || self.saw_field_after_swap {
            return Err(serde::ser::Error::custom(
                "prepared bundle swap-remove field was not the final serialized field",
            ));
        }
        serde::ser::SerializeStruct::end(self.inner)
    }
}

impl<'a, W: std::io::Write> serde::Serializer for SwapRemoveDigestSerializer<'a, W> {
    type Ok = ();
    type Error = serde_json::Error;
    type SerializeSeq = serde::ser::Impossible<(), serde_json::Error>;
    type SerializeTuple = serde::ser::Impossible<(), serde_json::Error>;
    type SerializeTupleStruct = serde::ser::Impossible<(), serde_json::Error>;
    type SerializeTupleVariant = serde::ser::Impossible<(), serde_json::Error>;
    type SerializeMap = serde::ser::Impossible<(), serde_json::Error>;
    type SerializeStruct = SwapRemoveDigestStruct<
        'a,
        <&'a mut serde_json::Serializer<W> as serde::Serializer>::SerializeStruct,
    >;
    type SerializeStructVariant = serde::ser::Impossible<(), serde_json::Error>;

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        let inner = self.inner.serialize_struct(name, len)?;
        Ok(SwapRemoveDigestStruct {
            inner,
            swap_key: self.swap_key,
            swap_value: self.swap_value,
            saw_swap_key: false,
            saw_field_after_swap: false,
        })
    }

    fn serialize_bool(self, _: bool) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_i8(self, _: i8) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_i16(self, _: i16) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_i32(self, _: i32) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_i64(self, _: i64) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_u8(self, _: u8) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_u16(self, _: u16) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_u32(self, _: u32) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_u64(self, _: u64) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_f32(self, _: f32) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_f64(self, _: f64) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_char(self, _: char) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_str(self, _: &str) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_none(self) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_some<T: ?Sized + serde::Serialize>(self, _: &T) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_unit(self) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Err(serde::ser::Error::custom(
            "prepared bundle did not encode as an object",
        ))
    }
}

fn prepared_bundle_digest(bundle: &Bundle) -> Result<String, BundleError> {
    let encode_err = |error: serde_json::Error| BundleError::PreparedEncode {
        detail: error.to_string(),
    };
    let (swap_key, swap_json) = if !bundle.cli.is_empty() {
        (
            "cli",
            serde_json::to_string(&bundle.cli).map_err(encode_err)?,
        )
    } else {
        (
            "permission_modes",
            serde_json::to_string(&bundle.permission_modes).map_err(encode_err)?,
        )
    };
    let swap_value = serde_json::value::RawValue::from_string(swap_json).map_err(encode_err)?;
    let mut writer = Sha256Writer(Sha256::new());
    let mut serializer = serde_json::Serializer::new(&mut writer);
    serde::Serialize::serialize(
        bundle,
        SwapRemoveDigestSerializer {
            inner: &mut serializer,
            swap_key,
            swap_value: swap_value.as_ref(),
        },
    )
    .map_err(encode_err)?;
    Ok(hex_digest(writer.0.finalize().as_slice()))
}

/// Compute and store `bundle.digest` over the canonical prepared bundle JSON.
pub fn set_bundle_digest(bundle: &mut Bundle) -> Result<(), BundleError> {
    let digest = prepared_bundle_digest(bundle)?;
    bundle.digest = digest;
    Ok(())
}

/// Lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn digest_bytes(bytes: &[u8]) -> String {
    hex_digest(Sha256::digest(bytes).as_slice())
}

/// Whether `values` is strictly ascending.
pub fn is_strictly_sorted<'a>(values: impl Iterator<Item = &'a str>) -> bool {
    let mut previous = None;
    for value in values {
        if previous.is_some_and(|previous| previous >= value) {
            return false;
        }
        previous = Some(value);
    }
    true
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

/// Normalize a relative `/`-separated bundle source path, rejecting escapes.
pub fn normalize_source_path(source_name: &str, path: &str) -> Result<String, BundleError> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return Err(BundleError::InvalidSourcePath {
            source_name: source_name.to_string(),
            path: path.to_string(),
        });
    }
    let mut normalized = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                return Err(BundleError::InvalidSourcePath {
                    source_name: source_name.to_string(),
                    path: path.to_string(),
                });
            }
            value => normalized.push(value),
        }
    }
    if normalized.is_empty() {
        return Err(BundleError::InvalidSourcePath {
            source_name: source_name.to_string(),
            path: path.to_string(),
        });
    }
    Ok(normalized.join("/"))
}

/// Validate a bundle's identity id and version string.
pub fn validate_identity(bundle_id: &str, version: &str) -> Result<(), BundleError> {
    let valid_id = bundle_id.contains('/')
        && bundle_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.'));
    if !valid_id {
        return Err(BundleError::InvalidIdentity {
            bundle_id: bundle_id.to_string(),
            value: bundle_id.to_string(),
        });
    }
    if version.trim().is_empty() {
        return Err(BundleError::InvalidIdentity {
            bundle_id: bundle_id.to_string(),
            value: version.to_string(),
        });
    }
    Ok(())
}

/// Whether `id` is a `<publisher>/<name>` bundle id of ASCII alphanumerics, `-`, `_`, or `.`.
#[must_use]
pub fn is_bundle_identity(id: &str) -> bool {
    let valid_segment = |seg: &str| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    id.split_once('/')
        .is_some_and(|(publisher, name)| valid_segment(publisher) && valid_segment(name))
}

/// Validate a bundle override target identity (`<publisher>/<name>`, non-self).
pub fn validate_override_target(bundle_id: &str, target: &str) -> Result<(), BundleError> {
    let invalid = |detail: &str| BundleError::InvalidOverride {
        bundle_id: bundle_id.to_string(),
        target: target.to_string(),
        detail: detail.to_string(),
    };
    if !target.contains('/') {
        return Err(invalid(
            "target must have `<publisher>/<name>` identity form",
        ));
    }
    if !is_bundle_identity(target) {
        return Err(invalid(
            "target must be `<publisher>/<name>` using ASCII alphanumeric, `-`, `_`, or `.`",
        ));
    }
    if target == bundle_id {
        return Err(invalid("a bundle cannot override itself"));
    }
    Ok(())
}

/// Validate manifest-level and tool-level `overrides` declarations, enforcing
/// that `todo` and `rewrite` can never be overridden by any bundle.
pub fn validate_overrides(
    bundle_id: &str,
    manifest_overrides: Option<&str>,
    tools: &[PreparedResource],
) -> Result<(), BundleError> {
    if let Some(target) = manifest_overrides {
        validate_override_target(bundle_id, target)?;
    }
    for tool in tools {
        if let Some(target) = tool.overrides.as_deref() {
            validate_override_target(bundle_id, target)?;
        }
        if tool.overrides.is_some() || manifest_overrides.is_some() {
            for candidate in std::iter::once(tool.local_id.as_str())
                .chain(tool.aliases.iter().map(String::as_str))
            {
                if RESERVED_OVERRIDE_TOOLS.contains(&candidate) {
                    return Err(BundleError::ReservedToolOverride {
                        bundle_id: bundle_id.to_string(),
                        tool: candidate.to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Validate `requires`, `default_agent`, and `can_spawn: ["*"]`.
pub fn validate_relations(
    bundle_id: &str,
    requires: &[String],
    default_agent: Option<&AgentName>,
    agents: &[PreparedAgent],
) -> Result<(), BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    if let Some(required) = requires
        .iter()
        .find(|required| !is_bundle_identity(required) || *required == bundle_id)
    {
        return Err(invalid(format!(
            "requires entry `{required}` must be the `<publisher>/<name>` id of another bundle"
        )));
    }
    if let Some(name) = default_agent
        && !agents
            .iter()
            .any(|agent| agent.id == *name && agent.role == AgentRole::Main && !agent.private)
    {
        return Err(invalid(format!(
            "default_agent `{name}` must name a non-private `role: main` Agent of this bundle"
        )));
    }
    for agent in agents {
        if !agent
            .can_spawn
            .iter()
            .any(|target| target.as_str() == SPAWN_ANY_AGENT)
        {
            continue;
        }
        if agent.can_spawn.len() > 1 {
            return Err(invalid(format!(
                "agent `{}`: can_spawn `*` cannot be combined with agent ids",
                agent.id
            )));
        }
    }
    Ok(())
}

/// Validate a prepared TUI extension declaration against the bundle's extension resources.
pub fn validate_tui(
    tui: &PreparedTuiExtension,
    extensions: &[PreparedResource],
) -> Result<(), String> {
    if tui.api_version != 2 {
        return Err("tui.api_version must be 2".to_string());
    }
    let parts = tui.sdk.split('.').collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len())
        || parts[0] != "2"
        || parts.iter().any(|part| {
            part.is_empty()
                || !part.bytes().all(|byte| byte.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
        })
    {
        return Err("tui.sdk must be major.minor[.patch] with major 2".to_string());
    }
    if normalize_source_path("tui", &tui.entry).as_deref() != Ok(tui.entry.as_str())
        || tui.entry.contains(':')
        || ![".ts", ".js", ".mjs"]
            .iter()
            .any(|suffix| tui.entry.ends_with(suffix))
        || !extensions
            .iter()
            .any(|resource| resource.source_path == tui.entry && resource.binary_base64.is_none())
    {
        return Err("tui.entry must name a canonical TS/JS extension resource".to_string());
    }
    const PERMISSIONS: &[&str] = &[
        "fs.read",
        "tui.panel",
        "tui.render",
        "tui.status_item",
        "tui.session.read",
        "tui.transcript.read",
        "tui.transcript.embed",
        "tui.workspace.read",
        "workspace.git.read",
        "tui.action",
        "tui.sessions.read",
        "tui.projects.read",
        "tui.todos.read",
        "tui.status.read",
        "tui.keys",
        "tui.session.control",
        "tui.project.control",
        "tui.bundle_api",
        "tui.extension_state.read",
    ];
    let mut seen = BTreeSet::new();
    for permission in &tui.permissions {
        if permission.len() > 64
            || !PERMISSIONS.contains(&permission.as_str())
            || !seen.insert(permission)
        {
            return Err(format!(
                "tui.permissions: unknown or duplicate permission `{permission}`"
            ));
        }
    }
    Ok(())
}

/// Validate that an agent's resource-view aliases do not collide with local tool/skill names.
pub fn validate_resource_views(
    bundle_id: &str,
    agent: &PreparedAgent,
    tools: &[PreparedResource],
    skills: &[PreparedResource],
) -> Result<(), BundleError> {
    let occupied = tools
        .iter()
        .chain(skills)
        .flat_map(|resource| {
            std::iter::once(resource.local_id.as_str())
                .chain(resource.aliases.iter().map(String::as_str))
        })
        .collect::<BTreeSet<_>>();
    if let Some(alias) = agent
        .resource_view
        .aliases
        .keys()
        .find(|alias| occupied.contains(alias.as_str()))
    {
        return Err(BundleError::AliasCollision {
            bundle_id: bundle_id.to_string(),
            name: alias.clone(),
        });
    }
    Ok(())
}

/// Validate declared URI schemas and return them sorted by scheme.
pub fn validate_schemas(
    bundle_id: &str,
    schemas: &[PreparedSchema],
    tools: &[PreparedResource],
) -> Result<Vec<PreparedSchema>, BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    let tool_ids: BTreeSet<&str> = tools.iter().map(|tool| tool.local_id.as_str()).collect();
    let mut seen = BTreeSet::new();
    let mut prepared = Vec::with_capacity(schemas.len());
    for schema in schemas {
        if INTERNAL_SCHEMES.contains(&schema.scheme.as_str()) {
            return Err(invalid(format!(
                "schemas: scheme `{}` is reserved for internal handles and cannot be declared",
                schema.scheme
            )));
        }
        if !is_valid_scheme_token(&schema.scheme) {
            return Err(invalid(format!(
                "schemas: scheme `{}` must be a `[a-zA-Z0-9_-]` token of at least two \
                 characters without `__`",
                schema.scheme
            )));
        }
        if !seen.insert(schema.scheme.as_str()) {
            return Err(invalid(format!(
                "schemas: scheme `{}` is declared more than once",
                schema.scheme
            )));
        }
        if !tool_ids.contains(schema.tool.as_str()) {
            return Err(invalid(format!(
                "schemas: scheme `{}` references tool `{}` which the bundle does not declare",
                schema.scheme, schema.tool
            )));
        }
        prepared.push(schema.clone());
    }
    prepared.sort_by(|left, right| left.scheme.cmp(&right.scheme));
    Ok(prepared)
}

fn is_valid_scheme_token(scheme: &str) -> bool {
    scheme.len() >= 2
        && !scheme.contains("__")
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn validate_prepared_schema_rows(
    bundles: &[Bundle],
    rows: &[PreparedBundleSchemas],
) -> Result<(), BundleError> {
    if !is_strictly_sorted(rows.iter().map(|row| row.bundle_id.as_str())) {
        return Err(BundleError::NonCanonicalPreparedCatalog);
    }
    for row in rows {
        let Some(bundle) = bundles
            .iter()
            .find(|bundle| bundle.identity().id == row.bundle_id)
        else {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        };
        if !is_strictly_sorted(row.schemas.iter().map(|schema| schema.scheme.as_str())) {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        let prepared = validate_schemas(&row.bundle_id, &row.schemas, bundle.tools())?;
        if prepared != row.schemas {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
    }
    Ok(())
}

/// Validate declared HTTP API endpoints and return them sorted by id.
pub fn validate_apis(
    bundle_id: &str,
    apis: &[PreparedApi],
    process: Option<&PreparedProcessExtension>,
    extensions: &[PreparedResource],
) -> Result<Vec<PreparedApi>, BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    if apis.is_empty() {
        return Ok(Vec::new());
    }
    if process.is_none() {
        return Err(invalid(
            "apis: a bundle may declare API endpoints only with an explicit \
             `runtime` (`mode: process`) that serves them"
                .to_string(),
        ));
    }
    if apis.len() > MAX_APIS_PER_BUNDLE {
        return Err(invalid(format!(
            "apis: at most {MAX_APIS_PER_BUNDLE} endpoints may be declared"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut prepared = Vec::with_capacity(apis.len());
    let mut templates: Vec<(&PreparedApi, crate::ApiPathTemplate)> = Vec::with_capacity(apis.len());
    for api in apis {
        if !is_valid_api_id(&api.id) {
            return Err(invalid(format!(
                "apis: id `{}` must be a `[A-Za-z0-9._-]` token of at most \
                 {MAX_API_ID_BYTES} bytes starting with a letter or digit",
                api.id
            )));
        }
        if !seen.insert(api.id.as_str()) {
            return Err(invalid(format!(
                "apis: id `{}` is declared more than once",
                api.id
            )));
        }
        if api.description.len() > MAX_API_DESCRIPTION_BYTES
            || api.description.chars().any(char::is_control)
        {
            return Err(invalid(format!(
                "apis: description of `{}` must be at most {MAX_API_DESCRIPTION_BYTES} bytes \
                 without control characters",
                api.id
            )));
        }
        let template = crate::ApiPathTemplate::parse(&api.path).map_err(|reason| {
            invalid(format!(
                "apis: path `{}` of `{}` {reason}",
                api.path, api.id
            ))
        })?;
        if let Some((other, _)) = templates.iter().find(|(other, other_template)| {
            other.method == api.method
                && other.scope == api.scope
                && other_template.overlaps(&template)
        }) {
            return Err(invalid(format!(
                "apis: `{}` ({} {} {}) overlaps `{}` ({} {} {}): some request path \
                 would match both",
                api.id,
                api.method,
                api.scope,
                api.path,
                other.id,
                other.method,
                other.scope,
                other.path
            )));
        }
        let request_schema = api
            .request_schema
            .as_deref()
            .map(|path| {
                validate_api_schema_file(bundle_id, &api.id, "request_schema", path, extensions)
            })
            .transpose()?;
        let response_schema = api
            .response_schema
            .as_deref()
            .map(|path| {
                validate_api_schema_file(bundle_id, &api.id, "response_schema", path, extensions)
            })
            .transpose()?;
        templates.push((api, template));
        prepared.push(PreparedApi {
            id: api.id.clone(),
            method: api.method,
            scope: api.scope,
            path: api.path.clone(),
            description: api.description.clone(),
            request_schema,
            response_schema,
        });
    }
    prepared.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(prepared)
}

fn validate_api_schema_file(
    bundle_id: &str,
    api_id: &str,
    field: &str,
    path: &str,
    extensions: &[PreparedResource],
) -> Result<String, BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    let normalized = normalize_source_path(bundle_id, path).map_err(|_| {
        invalid(format!(
            "apis: {field} `{path}` of `{api_id}` is not a valid path"
        ))
    })?;
    let resource = extensions
        .iter()
        .find(|resource| resource.source_path == normalized && resource.binary_base64.is_none())
        .ok_or_else(|| {
            invalid(format!(
                "apis: {field} `{path}` of `{api_id}` must name a file declared under \
                 `extensions.files` (or `extensions.js`)"
            ))
        })?;
    match serde_json::from_str::<serde_json::Value>(&resource.content) {
        Ok(serde_json::Value::Object(_) | serde_json::Value::Bool(_)) => Ok(normalized),
        Ok(_) | Err(_) => Err(invalid(format!(
            "apis: {field} `{path}` of `{api_id}` must be a JSON Schema document \
             (a JSON object or boolean)"
        ))),
    }
}

fn is_valid_api_id(id: &str) -> bool {
    id.len() <= MAX_API_ID_BYTES
        && id
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn validate_prepared_api_rows(
    bundles: &[Bundle],
    processes: &[PreparedBundleProcess],
    rows: &[PreparedBundleApis],
) -> Result<(), BundleError> {
    if !is_strictly_sorted(rows.iter().map(|row| row.bundle_id.as_str())) {
        return Err(BundleError::NonCanonicalPreparedCatalog);
    }
    for row in rows {
        let bundle = bundles
            .iter()
            .find(|bundle| bundle.identity().id == row.bundle_id)
            .ok_or(BundleError::NonCanonicalPreparedCatalog)?;
        if row.apis.is_empty() || !is_strictly_sorted(row.apis.iter().map(|api| api.id.as_str())) {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        let process = processes
            .iter()
            .find(|process| process.bundle_id == row.bundle_id)
            .map(|process| &process.process);
        let prepared = validate_apis(&row.bundle_id, &row.apis, process, bundle.extensions())
            .map_err(|_| BundleError::NonCanonicalPreparedCatalog)?;
        if prepared != row.apis {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
    }
    Ok(())
}

/// Validate declared session permission modes and return them sorted by id.
pub fn validate_permission_modes(
    bundle_id: &str,
    modes: &[PreparedPermissionMode],
    has_approver_runtime: bool,
    hooks: &[PreparedResource],
) -> Result<Vec<PreparedPermissionMode>, BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    if modes.is_empty() {
        return Ok(Vec::new());
    }
    if !has_approver_runtime {
        return Err(invalid(
            "permission_modes: a bundle may declare permission modes only with an explicit \
             `runtime` (`mode: process` or native ABI v3 with hooks) that approves them"
                .to_string(),
        ));
    }
    if !hooks
        .iter()
        .any(|hook| hook.local_id == "permission.approve")
    {
        return Err(invalid(
            "permission_modes: a bundle that declares permission modes must declare the \
             `permission.approve` hook under `resources.hooks`"
                .to_string(),
        ));
    }
    if modes.len() > MAX_PERMISSION_MODES_PER_BUNDLE {
        return Err(invalid(format!(
            "permission_modes: at most {MAX_PERMISSION_MODES_PER_BUNDLE} modes may be declared"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut prepared = Vec::with_capacity(modes.len());
    for mode in modes {
        if !is_valid_permission_mode_id(&mode.id) {
            return Err(invalid(format!(
                "permission_modes: id `{}` must be a `[A-Za-z0-9._-]` token of at most \
                 {MAX_PERMISSION_MODE_ID_BYTES} bytes starting with a letter or digit",
                mode.id
            )));
        }
        if RESERVED_PERMISSION_MODE_IDS.contains(&mode.id.as_str()) {
            return Err(invalid(format!(
                "permission_modes: id `{}` is reserved for a built-in mode",
                mode.id
            )));
        }
        if !seen.insert(mode.id.as_str()) {
            return Err(invalid(format!(
                "permission_modes: id `{}` is declared more than once",
                mode.id
            )));
        }
        if mode.title.trim().is_empty()
            || mode.title.len() > MAX_PERMISSION_MODE_TITLE_BYTES
            || mode.title.chars().any(char::is_control)
        {
            return Err(invalid(format!(
                "permission_modes: title of `{}` must be 1 to {MAX_PERMISSION_MODE_TITLE_BYTES} \
                 bytes without control characters",
                mode.id
            )));
        }
        if mode.description.len() > MAX_PERMISSION_MODE_DESCRIPTION_BYTES
            || mode.description.chars().any(char::is_control)
        {
            return Err(invalid(format!(
                "permission_modes: description of `{}` must be at most \
                 {MAX_PERMISSION_MODE_DESCRIPTION_BYTES} bytes without control characters",
                mode.id
            )));
        }
        prepared.push(mode.clone());
    }
    prepared.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(prepared)
}

/// Whether the runtime declares native ABI v3 hooks.
pub fn native_v3_hooks(runtime: Option<&PreparedRuntime>) -> bool {
    runtime.is_some_and(|runtime| {
        runtime.kind == PreparedRuntimeKind::Native
            && runtime.abi_version == Some(3)
            && runtime
                .capabilities
                .contains(&PreparedNativeCapability::Hooks)
    })
}

fn is_valid_permission_mode_id(id: &str) -> bool {
    id.len() <= MAX_PERMISSION_MODE_ID_BYTES
        && id
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn validate_prepared_permission_mode_rows(
    bundles: &[Bundle],
    processes: &[PreparedBundleProcess],
    rows: &[PreparedBundlePermissionModes],
) -> Result<(), BundleError> {
    if !is_strictly_sorted(rows.iter().map(|row| row.bundle_id.as_str())) {
        return Err(BundleError::NonCanonicalPreparedCatalog);
    }
    for row in rows {
        let bundle = bundles
            .iter()
            .find(|bundle| bundle.identity().id == row.bundle_id)
            .ok_or(BundleError::NonCanonicalPreparedCatalog)?;
        if row.modes.is_empty()
            || !is_strictly_sorted(row.modes.iter().map(|mode| mode.id.as_str()))
        {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        let process = processes
            .iter()
            .find(|process| process.bundle_id == row.bundle_id)
            .map(|process| &process.process);
        let has_approver_runtime = process.is_some() || native_v3_hooks(bundle.runtime());
        let prepared = validate_permission_modes(
            &row.bundle_id,
            &row.modes,
            has_approver_runtime,
            bundle.hooks(),
        )
        .map_err(|_| BundleError::NonCanonicalPreparedCatalog)?;
        if prepared != row.modes {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
    }
    Ok(())
}

/// Validate process argv and the optional per-request timeout.
pub fn validate_process(command: &[String], timeout_ms: Option<u64>) -> Result<(), String> {
    if command.is_empty() {
        return Err("extensions.process: command must not be empty".to_string());
    }
    if let Some(arg) = command.iter().find(|arg| arg.trim().is_empty()) {
        return Err(format!(
            "extensions.process: command arguments must not be blank (got {arg:?})"
        ));
    }
    if let Some(timeout) = timeout_ms
        && !(1000..=3_600_000).contains(&timeout)
    {
        return Err(format!(
            "extensions.process.timeout_ms must be 1000..=3600000 (got {timeout})"
        ));
    }
    Ok(())
}

fn validate_prepared_process_rows(
    bundles: &[Bundle],
    rows: &[PreparedBundleProcess],
) -> Result<(), BundleError> {
    if !is_strictly_sorted(rows.iter().map(|row| row.bundle_id.as_str())) {
        return Err(BundleError::NonCanonicalPreparedCatalog);
    }
    for row in rows {
        if !bundles
            .iter()
            .any(|bundle| bundle.identity().id == row.bundle_id)
            || validate_process(&row.process.command, row.process.timeout_ms).is_err()
        {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
    }
    Ok(())
}

fn validate_native_binary_bindings(
    bundles: &[Bundle],
    rows: &[PreparedBundleProcess],
) -> Result<(), BundleError> {
    for bundle in bundles {
        let binaries = bundle
            .extensions()
            .iter()
            .filter(|resource| {
                resource.binary_base64.is_some() && !resource.stable_id.contains("/library/")
            })
            .collect::<Vec<_>>();
        if binaries.is_empty() {
            continue;
        }
        let Some(process) = rows
            .iter()
            .find(|row| row.bundle_id == bundle.identity().id)
            .map(|row| &row.process)
        else {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        };
        if process.kind != PreparedProcessKind::Rust {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
        let first = process
            .command
            .first()
            .map(String::as_str)
            .unwrap_or_default();
        if !binaries.iter().any(|binary| {
            first == binary.source_path
                || first == format!("${{BUNDLE_ROOT}}/{}", binary.source_path)
        }) {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        }
    }
    Ok(())
}

/// Normalize a JS entrypoint path (`.ts`, `.js`, `.mjs`, or `.cjs`).
pub fn normalize_js_entry(bundle_id: &str, path: &str) -> Result<String, BundleError> {
    let normalized = normalize_source_path(bundle_id, path)?;
    if ![".ts", ".js", ".mjs", ".cjs"]
        .iter()
        .any(|ext| normalized.ends_with(ext))
    {
        return Err(BundleError::InvalidManifest {
            source_name: bundle_id.to_string(),
            detail: format!("runtime.entry `{path}` must end with .ts, .js, .mjs, or .cjs"),
        });
    }
    Ok(normalized)
}

fn validate_prepared_runtime(bundle: &Bundle) -> bool {
    let Some(runtime) = bundle.runtime() else {
        return true;
    };
    if let Some(artifact) = &runtime.native_artifact {
        let library_matches = runtime.kind == PreparedRuntimeKind::Native
            && runtime.library.as_ref().is_some_and(|library| {
                bundle.extensions().iter().any(|resource| {
                    resource.source_path == *library && resource.digest == artifact.library_sha256
                })
            });
        if !library_matches {
            return false;
        }
    }
    match runtime.kind {
        PreparedRuntimeKind::Static => {
            runtime.mode.is_none()
                && runtime.entry.is_none()
                && runtime.abi_version.is_none()
                && runtime.crate_dir.is_none()
                && runtime.library.is_none()
                && runtime.capabilities.is_empty()
                && bundle.process.is_none()
        }
        PreparedRuntimeKind::Js => {
            if runtime.abi_version.is_some()
                || runtime.crate_dir.is_some()
                || runtime.library.is_some()
                || !runtime.capabilities.is_empty()
            {
                return false;
            }
            let entry_ok = runtime.entry.as_deref().is_none_or(|entry| {
                normalize_js_entry(&bundle.identity().id, entry).as_deref() == Ok(entry)
                    && bundle
                        .extensions()
                        .iter()
                        .any(|res| res.source_path == entry && res.binary_base64.is_none())
            });
            if !entry_ok {
                return false;
            }
            match runtime.mode {
                Some(PreparedJsRuntimeMode::Managed) => {
                    runtime.entry.is_some() && bundle.process.is_none()
                }
                Some(PreparedJsRuntimeMode::Process) => bundle
                    .process
                    .as_ref()
                    .is_some_and(|proc| proc.kind == PreparedProcessKind::Bun),
                Some(PreparedJsRuntimeMode::Claude) => {
                    runtime.entry.is_none()
                        && bundle
                            .process
                            .as_ref()
                            .is_some_and(|proc| proc.kind == PreparedProcessKind::Claude)
                }
                None => false,
            }
        }
        PreparedRuntimeKind::Native => {
            // Legacy majors remain decodable for installed registry inventory and upgrades.
            if runtime.mode.is_some()
                || runtime.entry.is_some()
                || bundle.process.is_some()
                || !matches!(runtime.abi_version, Some(1..=3))
            {
                return false;
            }
            if !runtime
                .capabilities
                .windows(2)
                .all(|pair| pair[0] < pair[1])
            {
                return false;
            }
            if let Some(crate_dir) = &runtime.crate_dir
                && normalize_source_path(&bundle.identity().id, crate_dir).as_deref()
                    != Ok(crate_dir.as_str())
            {
                return false;
            }
            if let Some(library) = &runtime.library {
                if normalize_source_path(&bundle.identity().id, library).as_deref()
                    != Ok(library.as_str())
                {
                    return false;
                }
                if !bundle.extensions().iter().any(|res| {
                    res.source_path == *library
                        && res.binary_base64.is_some()
                        && res.stable_id.contains("/library/")
                }) {
                    return false;
                }
            }
            true
        }
    }
}

fn is_declared_point(name: &str) -> bool {
    name.split_once(':')
        .is_some_and(|(bundle, point)| bundle.contains('/') && !point.is_empty())
}

pub(crate) fn validate_bundle_hook_local_id(
    bundle: &Bundle,
    local_id: &str,
) -> Result<(), BundleError> {
    if local_id == "model.stream.permit"
        && !bundle.runtime().is_some_and(|runtime| {
            runtime.kind == PreparedRuntimeKind::Native && runtime.abi_version == Some(2)
        })
    {
        return Err(BundleError::UnsupportedBundleFeature {
            bundle_id: bundle.identity().id.clone(),
            feature: "hook:model.stream.permit (native ABI v2 only)".into(),
        });
    }
    validate_hook_local_id(&bundle.identity().id, local_id)
}

/// Validate the hook vocabulary before the bundle runtime is resolved.
/// Prepared validation restricts the legacy stream permit to native ABI v2.
pub fn validate_hook_local_id(bundle_id: &str, local_id: &str) -> Result<(), BundleError> {
    if matches!(
        local_id,
        "event"
            | "tool.execute.before"
            | "tool.execute.after"
            | "tool.visibility"
            | "command.execute.before"
            | "experimental.text.complete"
            | "message.user.before"
            | "chat.params"
            | "permission.ask"
            | "permission.approve"
            | "compaction.before"
            | "compaction.after"
            | "session.start"
            | "session.end"
            | "session.idle"
            | "session.error"
            | "session.restore"
            | "session.close.before"
            | "turn.admit"
            | "turn.stop"
            | "run.headless"
            | "runtime.restored"
            | "model.stream.permit"
            | "model.fallback"
    ) || is_declared_point(local_id)
    {
        return Ok(());
    }
    Err(BundleError::UnsupportedBundleFeature {
        bundle_id: bundle_id.to_string(),
        feature: format!("hook:{local_id}"),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod fastpath_tests {
    use crate::native_library_path_in;

    #[test]
    fn native_library_path_in_validates_hex_sha256() {
        let dir = std::path::Path::new("/tmp/native-cache");
        let upper = "ABCDEF0123456789".repeat(4);
        let resolved = native_library_path_in(dir, &upper).expect("valid sha256");
        assert_eq!(
            resolved,
            dir.join(format!(
                "{}.{}",
                upper.to_ascii_lowercase(),
                std::env::consts::DLL_EXTENSION
            ))
        );
        assert!(native_library_path_in(dir, "short").is_none());
        assert!(native_library_path_in(dir, &format!("../{}", "a".repeat(61))).is_none());
        assert!(native_library_path_in(dir, &"g".repeat(64)).is_none());
    }
}
