use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bundle_trust::{OfficialPolicy, TrustError, TrustedRoot, verify_artifact_bundle};

/// Signed registry advisory document served at `/v1/advisories.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisoryList {
    /// Wire schema version. The verifier accepts version 1.
    pub schema_version: u32,
    /// Publisher-provided RFC 3339 timestamp.
    pub generated_at: String,
    /// Yanked artifacts.
    pub(crate) advisories: Vec<AdvisoryEntry>,
}

/// One yanked artifact identified by bundle ID and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdvisoryEntry {
    /// Qualified bundle identifier.
    pub bundle_id: String,
    /// Version attached to the advisory.
    pub version: String,
    /// 64 hexadecimal characters representing the artifact SHA-256 digest.
    pub sha256: String,
    /// Publisher-provided severity.
    pub severity: String,
    /// Publisher-provided reason for the yank.
    pub reason: String,
}

/// Verify the exact signed advisory document bytes and decode the v1 schema.
///
/// Supply the advisory release policy. JSON digest strings may use either case.
pub fn verify_advisories(
    advisories_json: &[u8],
    sigstore_bundle_json: &str,
    trusted_root: &TrustedRoot,
    policy: &OfficialPolicy,
) -> Result<AdvisoryList, TrustError> {
    verify_artifact_bundle(
        Sha256::digest(advisories_json).into(),
        sigstore_bundle_json,
        trusted_root,
        policy,
    )?;
    let list: AdvisoryList = serde_json::from_slice(advisories_json)?;
    if list.schema_version != 1 {
        return Err(TrustError::AdvisorySchema(list.schema_version));
    }
    list.generated_at()?;
    for entry in &list.advisories {
        validate_digest(&entry.sha256)?;
    }
    Ok(list)
}

impl AdvisoryList {
    /// Parse the signed generation timestamp for freshness and ordering checks.
    pub(crate) fn generated_at(&self) -> Result<DateTime<FixedOffset>, TrustError> {
        Ok(DateTime::parse_from_rfc3339(&self.generated_at)?)
    }

    /// Reject an artifact whose bundle ID and SHA-256 appear in the list.
    pub fn check_artifact(&self, bundle_id: &str, sha256_hex: &str) -> Result<(), TrustError> {
        validate_digest(sha256_hex)?;
        if let Some(entry) = self.advisories.iter().find(|entry| {
            entry.bundle_id == bundle_id && entry.sha256.eq_ignore_ascii_case(sha256_hex)
        }) {
            return Err(TrustError::Yanked {
                bundle_id: entry.bundle_id.clone(),
                version: entry.version.clone(),
                sha256: entry.sha256.clone(),
                reason: entry.reason.clone(),
            });
        }
        Ok(())
    }
}

fn validate_digest(digest: &str) -> Result<(), TrustError> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(TrustError::InvalidAdvisoryDigest(digest.to_owned()));
    }
    Ok(())
}
