//! Offline verification of official hya bundle provenance and registry advisories.

mod advisory;
mod crypto;
mod oidc;
mod policy;
mod root;
mod verify;

pub use advisory::{AdvisoryEntry, AdvisoryList, verify_advisories};
pub use oidc::FulcioExtensions;
pub use policy::{OfficialPolicy, TrustTier};
pub use root::{
    load_trusted_root, load_trusted_root_with_digest, refresh_trusted_root_tuf, trusted_root_digest,
};
pub use sigstore_trust_root::TrustedRoot;
pub use verify::{BundleVerifier, VerifiedProvenance, verify_artifact_bundle};

/// A trust-root, provenance or advisory verification failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TrustError {
    /// The Sigstore bundle or the signed artifact failed verification.
    #[error("Sigstore verification failed: {0}")]
    Sigstore(#[from] Box<sigstore_verify::Error>),
    /// The trusted root could not be read, parsed or refreshed.
    #[error("Sigstore trusted root {context}: {source}")]
    TrustedRoot {
        /// Root source or cache destination.
        context: String,
        /// Underlying error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The bundle lacks a signing certificate.
    #[error("Sigstore bundle has no signing certificate")]
    MissingCertificate,
    /// The leaf is malformed X.509 DER.
    #[error("invalid Fulcio signing certificate: {0}")]
    InvalidCertificate(#[source] x509_cert::der::Error),
    /// A required claim is absent.
    #[error("missing Fulcio extension {0}")]
    MissingExtension(&'static str),
    /// A claim is duplicated or has an invalid encoding.
    #[error("invalid or duplicate Fulcio extension {0}")]
    InvalidExtension(&'static str),
    /// The v2 issuer did not match GitHub Actions.
    #[error("unexpected Fulcio OIDC issuer")]
    WrongIssuer,
    /// The numeric GitHub organization ID did not match.
    #[error("unexpected Fulcio repository owner ID")]
    WrongOwnerId,
    /// The source repository was outside the policy allowlist.
    #[error("unexpected Fulcio source repository URI")]
    WrongRepository,
    /// The signer did not match the configured tagged release workflow.
    #[error("unexpected Fulcio build signer URI")]
    WrongBuildSigner,
    /// The source ref was outside the Git tag namespace.
    #[error("expected a tagged Fulcio source repository ref")]
    WrongSourceRef,
    /// The runner was outside the GitHub-hosted runner environment.
    #[error("expected a github-hosted Fulcio runner")]
    WrongRunner,
    /// The signed advisory bytes were invalid JSON for the schema.
    #[error("invalid advisory JSON: {0}")]
    InvalidAdvisoryJson(#[from] serde_json::Error),
    /// The advisory declared an unsupported schema version.
    #[error("unsupported advisory schema version {0}")]
    AdvisorySchema(u32),
    /// An advisory timestamp was not RFC 3339.
    #[error("invalid advisory generated_at timestamp: {0}")]
    InvalidAdvisoryTimestamp(#[from] chrono::ParseError),
    /// An advisory digest or lookup digest was malformed.
    #[error("invalid advisory SHA-256 digest {0:?}")]
    InvalidAdvisoryDigest(String),
    /// A signed advisory yanked the requested artifact.
    #[error("artifact {bundle_id}@{version} ({sha256}) was yanked: {reason}")]
    Yanked {
        /// ID of the affected bundle.
        bundle_id: String,
        /// Version in the advisory.
        version: String,
        /// Affected artifact digest.
        sha256: String,
        /// Publisher explanation.
        reason: String,
    },
}
