use x509_cert::{
    Certificate,
    der::{Decode, asn1::Utf8StringRef},
};

use crate::bundle_trust::TrustError;

/// Claims read from a Fulcio leaf. Trust these only after cryptographic verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FulcioExtensions {
    /// OIDC issuer v2 (OID suffix 8).
    pub issuer_v2: Option<String>,
    /// Legacy OIDC issuer (OID suffix 1).
    pub legacy_issuer: Option<String>,
    /// Immutable source repository owner ID (OID suffix 17).
    pub source_repository_owner_id: Option<String>,
    /// Source repository URI (OID suffix 12).
    pub source_repository_uri: Option<String>,
    /// Build signer workflow URI (OID suffix 9).
    pub build_signer_uri: Option<String>,
    /// Source repository ref (OID suffix 14).
    pub source_repository_ref: Option<String>,
    /// Runner environment (OID suffix 11).
    pub runner_environment: Option<String>,
}

impl FulcioExtensions {
    /// Extract claims from a DER-encoded leaf, rejecting duplicates and malformed values.
    pub fn from_certificate_der(der: &[u8]) -> Result<Self, TrustError> {
        let cert = Certificate::from_der(der).map_err(TrustError::InvalidCertificate)?;
        let extensions = cert
            .tbs_certificate
            .extensions
            .as_deref()
            .unwrap_or_default();
        let read = |suffix, name| {
            let mut matches = extensions
                .iter()
                .filter(|ext| ext.extn_id.arcs().eq([1, 3, 6, 1, 4, 1, 57264, 1, suffix]));
            let Some(ext) = matches.next() else {
                return Ok(None);
            };
            if matches.next().is_some() {
                return Err(TrustError::InvalidExtension(name));
            }
            let bytes = ext.extn_value.as_bytes();
            let value = if suffix == 1 {
                std::str::from_utf8(bytes).map_err(|_| TrustError::InvalidExtension(name))?
            } else {
                Utf8StringRef::from_der(bytes)
                    .map_err(|_| TrustError::InvalidExtension(name))?
                    .as_str()
            };
            Ok(Some(value.to_owned()))
        };

        Ok(Self {
            issuer_v2: read(8, "OIDC issuer v2")?,
            legacy_issuer: read(1, "legacy OIDC issuer")?,
            source_repository_owner_id: read(17, "source repository owner ID")?,
            source_repository_uri: read(12, "source repository URI")?,
            build_signer_uri: read(9, "build signer URI")?,
            source_repository_ref: read(14, "source repository ref")?,
            runner_environment: read(11, "runner environment")?,
        })
    }

    /// Return the v2 issuer when present, or the legacy issuer otherwise.
    ///
    /// Official policy requires the v2 issuer.
    pub fn issuer(&self) -> Option<&str> {
        self.issuer_v2.as_deref().or(self.legacy_issuer.as_deref())
    }
}
