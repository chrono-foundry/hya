use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{FulcioExtensions, TrustError};

const ORG_URI: &str = "https://github.com/chrono-foundry/";
const BUNDLES_REPO: &str = "https://github.com/chrono-foundry/hya-bundles";
const REGISTRY_REPO: &str = "https://github.com/chrono-foundry/hya-registry";
const TAG_PREFIX: &str = "refs/tags/";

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

/// The allowed source repositories and release workflow for official artifacts.
#[derive(Debug, Clone)]
pub struct OfficialPolicy {
    source_repositories: Vec<String>,
    build_signer_uri_prefix: String,
}

impl OfficialPolicy {
    /// Configure exact source repository URIs and a workflow URI through its filename.
    ///
    /// The GitHub issuer, Chrono Foundry owner ID, tagged refs and hosted-runner
    /// requirements also apply to custom policies.
    pub fn new(
        source_repositories: impl IntoIterator<Item = impl Into<String>>,
        signer_uri: impl std::fmt::Display,
    ) -> Self {
        Self {
            source_repositories: source_repositories.into_iter().map(Into::into).collect(),
            build_signer_uri_prefix: format!("{signer_uri}@{TAG_PREFIX}"),
        }
    }

    /// Accept the centralized hya-bundles release workflow.
    pub fn hya_official_bundles() -> Self {
        Self::new(
            [BUNDLES_REPO, REGISTRY_REPO],
            format_args!("{BUNDLES_REPO}/.github/workflows/release-official-bundle.yml"),
        )
    }

    /// Accept the hya-registry advisory release workflow.
    pub fn hya_official_advisories() -> Self {
        Self::new(
            [REGISTRY_REPO],
            format_args!("{REGISTRY_REPO}/.github/workflows/release-advisories.yml"),
        )
    }

    /// Enforce the six required Fulcio v2 claims.
    pub fn evaluate(&self, ext: &FulcioExtensions) -> Result<(), TrustError> {
        fn required<'a>(
            value: &'a Option<String>,
            name: &'static str,
        ) -> Result<&'a str, TrustError> {
            value.as_deref().ok_or(TrustError::MissingExtension(name))
        }

        if required(&ext.issuer_v2, "OIDC issuer v2")?
            != "https://token.actions.githubusercontent.com"
        {
            return Err(TrustError::WrongIssuer);
        }
        if required(
            &ext.source_repository_owner_id,
            "source repository owner ID",
        )? != "338064108"
        {
            return Err(TrustError::WrongOwnerId);
        }
        let repo = required(&ext.source_repository_uri, "source repository URI")?;
        if !repo.starts_with(ORG_URI)
            || !self
                .source_repositories
                .iter()
                .any(|allowed| allowed == repo)
        {
            return Err(TrustError::WrongRepository);
        }
        let signer = required(&ext.build_signer_uri, "build signer URI")?;
        if !signer.starts_with(ORG_URI) || !has_suffix(signer, &self.build_signer_uri_prefix) {
            return Err(TrustError::WrongBuildSigner);
        }
        if !has_suffix(
            required(&ext.source_repository_ref, "source repository ref")?,
            TAG_PREFIX,
        ) {
            return Err(TrustError::WrongSourceRef);
        }
        if required(&ext.runner_environment, "runner environment")? != "github-hosted" {
            return Err(TrustError::WrongRunner);
        }
        Ok(())
    }

    /// Stable SHA-256 fingerprint of this policy for attestation cache keys.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"hya-official-policy-v1\0");
        hasher.update(b"https://token.actions.githubusercontent.com\0");
        hasher.update(b"338064108\0");
        hasher.update(ORG_URI.as_bytes());
        hasher.update(b"\0");
        hasher.update((self.build_signer_uri_prefix.len() as u64).to_le_bytes());
        hasher.update(self.build_signer_uri_prefix.as_bytes());
        let mut repos: Vec<&str> = self
            .source_repositories
            .iter()
            .map(String::as_str)
            .collect();
        repos.sort_unstable();
        repos.dedup();
        hasher.update((repos.len() as u64).to_le_bytes());
        for repo in repos {
            hasher.update((repo.len() as u64).to_le_bytes());
            hasher.update(repo.as_bytes());
        }
        hasher.finalize().into()
    }
}

fn has_suffix(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|suffix| !suffix.is_empty())
}
