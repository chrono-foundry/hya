use sigstore_types::{ArtifactDigest, Bundle, KindVersion, Sha256Hash};
use sigstore_verify::{VerificationPolicy, Verifier};

use crate::{FulcioExtensions, OfficialPolicy, TrustError, TrustTier, TrustedRoot};

/// Provenance authenticated by Sigstore and accepted by the official policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProvenance {
    /// Official trust tier assigned by the supplied policy.
    pub trust_tier: TrustTier,
    /// Authenticated claims from the signing certificate.
    pub extensions: FulcioExtensions,
    /// First verified Rekor inclusion-proof leaf index, or signed entry index.
    pub rekor_log_index: Option<u64>,
}

/// Verify an artifact digest against a message signature or DSSE bundle offline.
///
/// Checks the signature, certificate chain, certificate transparency and bundle
/// evidence against the given root, then applies the official identity policy.
pub fn verify_artifact_bundle(
    artifact_sha256: [u8; 32],
    sigstore_bundle_json: &str,
    trusted_root: &TrustedRoot,
    policy: &OfficialPolicy,
) -> Result<VerifiedProvenance, TrustError> {
    crate::crypto::ensure_provider();
    let bundle = Bundle::from_json(sigstore_bundle_json)
        .map_err(|err| Box::new(sigstore_verify::Error::from(err)))?;
    let cert = bundle
        .signing_certificate()
        .ok_or(TrustError::MissingCertificate)?;
    let digest = ArtifactDigest::from(Sha256Hash::new(artifact_sha256));
    Verifier::new(trusted_root)
        .and_then(|verifier| verifier.verify(digest, &bundle, &VerificationPolicy::any_identity()))
        .map_err(Box::new)?;
    let extensions = FulcioExtensions::from_certificate_der(cert.as_bytes())?;
    policy.evaluate(&extensions)?;
    Ok(VerifiedProvenance {
        trust_tier: TrustTier::Official,
        extensions,
        rekor_log_index: bundle
            .verification_material
            .tlog_entries
            .iter()
            .find_map(|entry| {
                if let Some(proof) = &entry.inclusion_proof {
                    let index = if entry.kind_version == KindVersion::HashedRekordV002 {
                        entry.log_index
                    } else {
                        proof.log_index
                    };
                    Some(index.into())
                } else {
                    entry
                        .inclusion_promise
                        .as_ref()
                        .map(|_| entry.log_index.into())
                }
            }),
    })
}
