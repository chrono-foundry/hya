use crate::bundle::{
    Bundle, PreparedApi, PreparedBundleApis, PreparedBundlePermissionModes, PreparedBundleProcess,
    PreparedBundleSchemas, PreparedPermissionMode, PreparedProcessExtension, PreparedSchema,
};
use hya_native_v3_wire::domain::AgentName;

/// Derived catalog index row; never persisted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedBundleIndex {
    /// Bundle identity id.
    pub bundle_id: String,
    /// Bundle version string.
    pub version: String,
    /// Bundle content digest.
    pub digest: String,
    /// Stable ids of all Agents this bundle exports.
    pub agent_ids: Vec<AgentName>,
}

/// One decoded Bundle with derived runtime lookups and its canonical stored bytes.
#[derive(Clone, Debug)]
pub struct PreparedCatalog {
    pub(crate) trust_tier: crate::bundle::TrustTier,
    pub(crate) bundle: std::sync::Arc<Bundle>,
    pub(crate) index: Vec<PreparedBundleIndex>,
    pub(crate) schemas: Vec<PreparedBundleSchemas>,
    pub(crate) process_extensions: Vec<PreparedBundleProcess>,
    pub(crate) apis: Vec<PreparedBundleApis>,
    pub(crate) permission_modes: Vec<PreparedBundlePermissionModes>,
    pub(crate) bytes: Vec<u8>,
    pub(crate) digest: String,
}

impl PreparedCatalog {
    /// Apply the provenance independently verified by the host for these bytes.
    pub fn set_verified_trust(&mut self, tier: crate::bundle::TrustTier) {
        self.trust_tier = tier;
    }

    /// Prepared installable payloads in catalog order.
    #[must_use]
    pub fn bundles(&self) -> &[Bundle] {
        std::slice::from_ref(self.bundle.as_ref())
    }

    /// Compact index reconstructed from the prepared Bundle on load.
    #[must_use]
    pub fn index(&self) -> &[PreparedBundleIndex] {
        &self.index
    }

    /// Per-bundle schema-extension declarations, sorted by bundle id.
    #[must_use]
    pub fn schemas(&self) -> &[PreparedBundleSchemas] {
        &self.schemas
    }

    /// The schema extensions one bundle declares, or an empty slice.
    #[must_use]
    pub fn bundle_schemas(&self, bundle_id: &str) -> &[PreparedSchema] {
        self.schemas
            .iter()
            .find(|row| row.bundle_id == bundle_id)
            .map(|row| row.schemas.as_slice())
            .unwrap_or(&[])
    }

    /// Per-bundle process-extension declarations, sorted by bundle id.
    #[must_use]
    pub fn process_extensions(&self) -> &[PreparedBundleProcess] {
        &self.process_extensions
    }

    /// The process extension one bundle declares, if any.
    #[must_use]
    pub fn bundle_process(&self, bundle_id: &str) -> Option<&PreparedProcessExtension> {
        self.process_extensions
            .iter()
            .find(|row| row.bundle_id == bundle_id)
            .map(|row| &row.process)
    }

    /// Per-bundle HTTP endpoint declarations, sorted by bundle id.
    #[must_use]
    pub fn apis(&self) -> &[PreparedBundleApis] {
        &self.apis
    }

    /// The endpoints one bundle declares, or an empty slice.
    #[must_use]
    pub fn bundle_apis(&self, bundle_id: &str) -> &[PreparedApi] {
        self.apis
            .iter()
            .find(|row| row.bundle_id == bundle_id)
            .map(|row| row.apis.as_slice())
            .unwrap_or(&[])
    }

    /// Per-bundle permission-mode declarations, sorted by bundle id.
    #[must_use]
    pub fn permission_modes(&self) -> &[PreparedBundlePermissionModes] {
        &self.permission_modes
    }

    /// The permission modes one bundle declares, or an empty slice.
    #[must_use]
    pub fn bundle_permission_modes(&self, bundle_id: &str) -> &[PreparedPermissionMode] {
        self.permission_modes
            .iter()
            .find(|row| row.bundle_id == bundle_id)
            .map(|row| row.modes.as_slice())
            .unwrap_or(&[])
    }

    /// Canonical JSON bytes of the prepared document (what the registry stores).
    /// Empty after [`Self::discard_bytes`].
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Release [`Self::bytes`] from a catalog that will not be re-encoded,
    /// compared, or packaged; [`Self::digest`] still names them.
    ///
    /// A runtime catalog loaded from the registry would otherwise hold a
    /// second copy of every embedded native library for the process lifetime.
    pub fn discard_bytes(&mut self) {
        self.bytes = Vec::new();
    }

    /// SHA-256 hex digest of [`Self::bytes`].
    #[must_use]
    pub fn digest(&self) -> &str {
        &self.digest
    }
}
