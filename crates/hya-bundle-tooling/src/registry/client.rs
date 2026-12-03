use std::{
    io::Read as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context as _;
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use hya_app::bundle_registry::{BundleInstallProvenance, load_bundle_trusted_root};
use hya_bundle_trust::{AdvisoryList, OfficialPolicy, verify_advisories};
use reqwest::{StatusCode, Url, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use super::{
    RegistryAbiSnapshot, RegistryArtifact, RegistryBundleManifest, RegistryDiscovery,
    RegistryEntry, RegistryIndex, RegistryProfile, atomic_json, config::validate_url, digest,
    qualified_id, schema::v1, segment,
};

const METADATA_LIMIT: usize = 8 * 1024 * 1024;

/// Static registry connection with per-command discovery and advisory reuse.
#[derive(Clone, Debug)]
pub struct RegistryClient {
    root: Url,
    name: String,
    http: reqwest::Client,
    discovery: Arc<OnceCell<RegistryDiscovery>>,
    warned_v1: Arc<AtomicBool>,
    advisories: Arc<OnceCell<Option<Advisories>>>,
}

#[derive(Debug)]
pub(super) struct Advisories {
    pub(super) bytes: Vec<u8>,
    pub(super) signature: Option<String>,
    list: AdvisoryList,
}

/// Fetched archive whose digest and available provenance have been verified.
pub struct VerifiedArchive {
    /// Exact archive contents.
    pub bytes: Vec<u8>,
    /// Detached Sigstore JSON when published.
    pub sigstore: Option<String>,
    /// Verified proof for the user registry.
    pub provenance: Option<BundleInstallProvenance>,
}

#[derive(Serialize, Deserialize)]
struct CachedIndex {
    url: String,
    etag: String,
    index: RegistryIndex,
}

enum Fetch {
    Missing,
    Unchanged,
    Data(Vec<u8>, Option<String>),
}

impl RegistryClient {
    /// Construct a client without accessing the registry.
    ///
    /// # Errors
    /// The entry is invalid or the HTTP client cannot be built.
    pub fn new(entry: RegistryEntry) -> anyhow::Result<Self> {
        let root = entry.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let from_https = attempt
                    .previous()
                    .last()
                    .is_some_and(|url| url.scheme() == "https");
                if attempt.previous().len() >= 10
                    || validate_url(attempt.url()).is_err()
                    || attempt.url().scheme() == "file"
                    || (from_https && attempt.url().scheme() != "https")
                {
                    attempt.error("unsafe registry redirect")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        Ok(Self {
            root,
            name: entry.name,
            http,
            discovery: Arc::default(),
            warned_v1: Arc::default(),
            advisories: Arc::default(),
        })
    }

    /// Name used to select the registry.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn is_official(&self) -> bool {
        self.name == "official"
    }

    pub(super) fn root(&self) -> &Url {
        &self.root
    }

    pub(super) fn is_https(&self) -> bool {
        self.root.scheme() == "https"
    }

    fn cache_dir(&self) -> anyhow::Result<PathBuf> {
        Ok(hya_cache_dir()?.join("registry").join(&self.name))
    }

    pub(super) fn url(&self, path: &str) -> anyhow::Result<Url> {
        let url = self.root.join(path.trim_start_matches('/'))?;
        validate_url(&url)?;
        anyhow::ensure!(
            url.scheme() != "file" || self.root.scheme() == "file",
            "network registries cannot reference local files"
        );
        anyhow::ensure!(
            !self.is_https() || url.scheme() == "https",
            "HTTPS registry {} cannot reference non-HTTPS URL: {url}",
            self.name
        );
        Ok(url)
    }

    fn warn_for_v1_url(&self, url: &Url) {
        if url.path().contains("/v1/") || url.path().ends_with("/.well-known/hya-registry.json") {
            self.warn_v1();
        }
    }

    async fn fetch(&self, url: &Url, etag: Option<&str>, limit: usize) -> anyhow::Result<Fetch> {
        self.warn_for_v1_url(url);
        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid file URL {url}"))?;
            let canonical = match path.canonicalize() {
                Ok(path) => path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Fetch::Missing);
                }
                Err(error) => return Err(error).with_context(|| format!("resolve {url}")),
            };
            let root = self
                .root
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid registry file root"))?
                .canonicalize()?;
            anyhow::ensure!(
                canonical.starts_with(root),
                "registry file escapes its root: {url}"
            );
            let mut bytes = Vec::new();
            std::fs::File::open(canonical)?
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)?;
            anyhow::ensure!(
                bytes.len() <= limit,
                "registry response exceeds {limit} bytes: {url}"
            );
            return Ok(Fetch::Data(bytes, None));
        }

        let mut request = self.http.get(url.clone());
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let mut response = request.send().await.with_context(|| format!("GET {url}"))?;
        self.warn_for_v1_url(response.url());
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(Fetch::Missing),
            StatusCode::NOT_MODIFIED if etag.is_some() => return Ok(Fetch::Unchanged),
            status => anyhow::ensure!(status.is_success(), "GET {url}: HTTP {status}"),
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            anyhow::ensure!(
                chunk.len() <= limit - bytes.len(),
                "registry response exceeds {limit} bytes: {url}"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(Fetch::Data(bytes, etag))
    }

    pub(super) async fn bytes(&self, url: &Url, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
        match self.fetch(url, None, limit).await? {
            Fetch::Data(bytes, _) => Ok(Some(bytes)),
            Fetch::Missing => Ok(None),
            Fetch::Unchanged => anyhow::bail!("unexpected 304 for {url}"),
        }
    }

    async fn json<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<Option<T>> {
        let url = self.url(path)?;
        self.bytes(&url, METADATA_LIMIT)
            .await?
            .map(|bytes| decode(&url, &bytes))
            .transpose()
    }

    fn warn_v1(&self) {
        if !self.warned_v1.swap(true, Ordering::Relaxed) {
            eprintln!(
                "warning: registry {} uses deprecated Registry v1 (/.well-known/hya-registry.json or /v1/); migrate to Registry v2. Official Registry v1 routes are scheduled for removal in Hya 0.59.0",
                self.name
            );
        }
    }

    async fn versioned_json<T: DeserializeOwned, V1: DeserializeOwned>(
        &self,
        path: &str,
        protocol: u32,
    ) -> anyhow::Result<Option<T>> {
        let url = self.url(path)?;
        self.bytes(&url, METADATA_LIMIT)
            .await?
            .map(|bytes| decode_versioned::<T, V1>(&url, &bytes, protocol))
            .transpose()
    }

    /// Prefer Registry v2 discovery, falling back to deprecated Registry v1 on absence.
    ///
    /// # Errors
    /// The document cannot be read or uses an unsupported protocol.
    pub async fn discovery(&self) -> anyhow::Result<&RegistryDiscovery> {
        self.discovery
            .get_or_try_init(|| async {
                if let Some(discovery) = self
                    .json::<RegistryDiscovery>(".well-known/hya-registry-v2.json")
                    .await?
                {
                    version(discovery.protocol_version, 2)?;
                    return Ok(discovery);
                }
                anyhow::ensure!(
                    self.root.as_str().trim_end_matches('/')
                        != super::OFFICIAL_REGISTRY_URL.trim_end_matches('/'),
                    "official registry requires /.well-known/hya-registry-v2.json"
                );
                self.warn_v1();
                let discovery = self
                    .versioned_json::<RegistryDiscovery, v1::RegistryDiscovery>(
                        ".well-known/hya-registry.json",
                        1,
                    )
                    .await?
                    .unwrap_or_else(|| default_discovery(self.name.clone(), 1));
                version(discovery.protocol_version, 1)?;
                Ok(discovery)
            })
            .await
    }

    /// Fetch the index, conditionally reusing the cached representation.
    ///
    /// # Errors
    /// The index cannot be read, decoded or cached.
    pub async fn index(&self) -> anyhow::Result<RegistryIndex> {
        let discovery = self.discovery().await?;
        let protocol = discovery.protocol_version;
        let url = self.url(&discovery.index_url)?;
        let cache = (url.scheme() != "file")
            .then(|| self.cache_dir().map(|dir| dir.join("index.json")))
            .transpose()?;
        let mut cached = None;
        if let Some(path) = &cache {
            match std::fs::read(path) {
                Ok(bytes) => {
                    let entry: CachedIndex = serde_json::from_slice(&bytes)
                        .with_context(|| format!("decode {}", path.display()))?;
                    if entry.url == url.as_str() {
                        cached = Some(entry);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", path.display()));
                }
            }
        }
        match self
            .fetch(
                &url,
                cached.as_ref().map(|entry| entry.etag.as_str()),
                METADATA_LIMIT,
            )
            .await?
        {
            Fetch::Unchanged => {
                let index = cached.context("304 without a cached index")?.index;
                version(index.schema_version, protocol)?;
                Ok(index)
            }
            Fetch::Missing => anyhow::bail!("registry index not found: {url}"),
            Fetch::Data(bytes, etag) => {
                let index =
                    decode_versioned::<RegistryIndex, v1::RegistryIndex>(&url, &bytes, protocol)?;
                version(index.schema_version, protocol)?;
                if let (Some(path), Some(etag)) = (cache, etag) {
                    let entry = CachedIndex {
                        url: url.into(),
                        etag,
                        index,
                    };
                    atomic_json(&path, &entry)?;
                    return Ok(entry.index);
                }
                Ok(index)
            }
        }
    }

    /// Fetch a bundle's version manifest, returning `None` on a missing route.
    ///
    /// # Errors
    /// The ID, document, or schema is invalid, or the request fails.
    pub async fn bundle(&self, id: &str) -> anyhow::Result<Option<RegistryBundleManifest>> {
        let (publisher, name) = qualified_id(id)?;
        let discovery = self.discovery().await?;
        let protocol = discovery.protocol_version;
        let path = discovery
            .bundle_url_template
            .replace("{id}", id)
            .replace("{publisher}", publisher)
            .replace("{name}", name);
        let manifest = self
            .versioned_json::<RegistryBundleManifest, v1::RegistryBundleManifest>(&path, protocol)
            .await?;
        if let Some(manifest) = &manifest {
            version(manifest.schema_version, protocol)?;
            anyhow::ensure!(
                manifest.id == id && manifest.publisher == publisher,
                "manifest identity does not match {id}"
            );
        }
        Ok(manifest)
    }

    /// Fetch a named profile from this registry.
    ///
    /// # Errors
    /// The name or document is invalid, or the request fails.
    pub async fn profile(&self, name: &str) -> anyhow::Result<Option<RegistryProfile>> {
        segment(name)?;
        let discovery = self.discovery().await?;
        let protocol = discovery.protocol_version;
        let Some(template) = &discovery.profile_url_template else {
            return Ok(None);
        };
        let profile = self
            .versioned_json::<RegistryProfile, v1::RegistryProfile>(
                &template.replace("{name}", name),
                protocol,
            )
            .await?;
        if let Some(profile) = &profile {
            version(profile.schema_version, protocol)?;
            anyhow::ensure!(
                profile.name == name,
                "profile identity does not match {name}"
            );
        }
        Ok(profile)
    }

    /// Fetch metadata for one native ABI digest.
    ///
    /// # Errors
    /// The digest or document is invalid, or the request fails.
    pub async fn abi_snapshot(
        &self,
        abi_digest: &str,
    ) -> anyhow::Result<Option<RegistryAbiSnapshot>> {
        let expected = digest(abi_digest)?;
        let discovery = self.discovery().await?;
        let protocol = discovery.protocol_version;
        let Some(template) = &discovery.abi_url_template else {
            return Ok(None);
        };
        let snapshot = self
            .versioned_json::<RegistryAbiSnapshot, v1::RegistryAbiSnapshot>(
                &template.replace("{abi_digest}", abi_digest),
                protocol,
            )
            .await?;
        if let Some(snapshot) = &snapshot {
            version(snapshot.schema_version, protocol)?;
            anyhow::ensure!(
                digest(&snapshot.abi_digest)? == expected,
                "ABI snapshot digest does not match {abi_digest}"
            );
        }
        Ok(snapshot)
    }

    pub(super) async fn advisories(
        &self,
        require_signed: bool,
    ) -> anyhow::Result<Option<&Advisories>> {
        let require_signed = require_signed || self.is_official();
        let discovery = self.discovery().await?;
        anyhow::ensure!(
            !require_signed || discovery.advisories_url.is_some(),
            "registry {} must declare advisories_url for signed advisories",
            self.name
        );
        let advisories = self
            .advisories
            .get_or_try_init(|| async {
                let path = discovery.advisories_url.as_deref().unwrap_or(
                    if discovery.protocol_version == 2 {
                        "v2/advisories.json"
                    } else {
                        "v1/advisories.json"
                    },
                );
                let url = self.url(path)?;
                let signature_url = sigstore_sidecar(&url);
                let Some(bytes) = self.bytes(&url, METADATA_LIMIT).await? else {
                    anyhow::ensure!(
                        discovery.advisories_url.is_none(),
                        "declared advisories are missing: {url}"
                    );
                    return Ok(None);
                };
                let signature = self
                    .bytes(&signature_url, METADATA_LIMIT)
                    .await?
                    .map(String::from_utf8)
                    .transpose()?;
                let list = if let Some(signature) = &signature {
                    let list = verify_advisories(
                        &bytes,
                        signature,
                        &load_bundle_trusted_root()?,
                        &OfficialPolicy::hya_official_advisories(),
                    )?;
                    let generated_at = list.generated_at()?;
                    if self.is_https() {
                        check_freshness(generated_at, Utc::now(), max_age()?)?;
                    }
                    self.record_advisory_timestamp(generated_at)?;
                    list
                } else {
                    decode_unsigned_advisories(&url, &bytes, require_signed)?
                };
                Ok(Some(Advisories {
                    bytes,
                    signature,
                    list,
                }))
            })
            .await?;
        anyhow::ensure!(
            !require_signed
                || advisories
                    .as_ref()
                    .is_some_and(|feed| feed.signature.is_some()),
            "registry {} requires signed advisories",
            self.name
        );
        Ok(advisories.as_ref())
    }

    fn record_advisory_timestamp(&self, generated_at: DateTime<FixedOffset>) -> anyhow::Result<()> {
        let dir = self.cache_dir()?;
        std::fs::create_dir_all(&dir)?;
        // Keep the lock on a separate file so replacing the JSON cannot release it.
        let lock = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("advisories.lock"))?;
        lock.lock()?;
        let path = dir.join("advisories-state.json");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let state: AdvisoryState = serde_json::from_slice(&bytes)
                    .with_context(|| format!("decode {}", path.display()))?;
                anyhow::ensure!(
                    generated_at >= state.generated_at,
                    "advisory rollback for {}: {generated_at} is older than {}",
                    self.name,
                    state.generated_at
                );
                if generated_at == state.generated_at {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        }
        atomic_json(&path, &AdvisoryState { generated_at })
    }

    /// Check the archive digest against the registry's current advisories.
    ///
    /// # Errors
    /// The advisory data is invalid or the artifact is yanked.
    pub async fn check_artifact(
        &self,
        id: &str,
        artifact: &RegistryArtifact,
        require_official: bool,
    ) -> anyhow::Result<()> {
        digest(&artifact.sha256)?;
        if let Some(advisories) = self
            .advisories(require_official || artifact.sigstore_bundle_url.is_some())
            .await?
        {
            advisories.list.check_artifact(id, &artifact.sha256)?;
        }
        Ok(())
    }

    /// Download, check the advisory list, and verify size, SHA-256 and Sigstore provenance.
    ///
    /// # Errors
    /// The download fails, is yanked, or fails integrity or provenance checks.
    pub async fn download(
        &self,
        id: &str,
        trust_tier: &str,
        artifact: &RegistryArtifact,
        require_official: bool,
    ) -> anyhow::Result<VerifiedArchive> {
        let require_official = require_official || self.is_official() || trust_tier == "official";
        self.check_artifact(id, artifact, require_official).await?;
        anyhow::ensure!(
            !require_official || artifact.sigstore_bundle_url.is_some(),
            "official artifact {id} requires a Sigstore bundle"
        );
        let url = self.url(&artifact.download_url)?;
        let size = usize::try_from(artifact.size_bytes)?;
        anyhow::ensure!(
            size <= hya_bundle::PUBLIC_PACKAGE_MAX_BYTES,
            "archive exceeds package size limit: {url}"
        );
        let bytes = self
            .bytes(&url, size)
            .await?
            .with_context(|| format!("archive not found: {url}"))?;
        anyhow::ensure!(bytes.len() == size, "archive size mismatch for {id}");
        anyhow::ensure!(
            Sha256::digest(&bytes)[..] == digest(&artifact.sha256)?,
            "archive SHA-256 mismatch for {id}"
        );
        let (sigstore, provenance) = if let Some(path) = &artifact.sigstore_bundle_url {
            let url = self.url(path)?;
            let signature = String::from_utf8(
                self.bytes(&url, METADATA_LIMIT)
                    .await?
                    .with_context(|| format!("Sigstore bundle not found: {url}"))?,
            )?;
            let proof = BundleInstallProvenance::verify(bytes.clone(), signature.clone())?;
            (Some(signature), Some(proof))
        } else {
            (None, None)
        };
        anyhow::ensure!(
            !require_official
                || provenance.as_ref().is_some_and(|proof| {
                    proof.trust_tier() == hya_bundle_trust::TrustTier::Official
                }),
            "official artifact {id} requires verified official provenance"
        );
        Ok(VerifiedArchive {
            bytes,
            sigstore,
            provenance,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct AdvisoryState {
    generated_at: DateTime<FixedOffset>,
}

pub(super) fn hya_cache_dir() -> anyhow::Result<PathBuf> {
    hya_cache_dir_from(
        std::env::var_os("HYA_HOME").as_deref(),
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn hya_cache_dir_from(
    hya_home: Option<&std::ffi::OsStr>,
    xdg_cache_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> anyhow::Result<PathBuf> {
    hya_paths::cache_dir_from(hya_home, xdg_cache_home, home)
        .context("set HYA_HOME, XDG_CACHE_HOME, or HOME to locate the hya cache")
}

fn decode_unsigned_advisories(
    url: &Url,
    bytes: &[u8],
    require_signed: bool,
) -> anyhow::Result<AdvisoryList> {
    anyhow::ensure!(
        !require_signed,
        "advisories at {url} require a Sigstore bundle"
    );
    let list: AdvisoryList = decode(url, bytes)?;
    version(list.schema_version, 1)?;
    list.generated_at()?;
    for entry in &list.advisories {
        digest(&entry.sha256)?;
    }
    Ok(list)
}

fn max_age() -> anyhow::Result<TimeDelta> {
    let max_age_days = match std::env::var("HYA_ADVISORY_MAX_AGE_DAYS") {
        Ok(value) => value.parse().context("parse HYA_ADVISORY_MAX_AGE_DAYS")?,
        Err(std::env::VarError::NotPresent) => 30,
        Err(error) => return Err(error).context("read HYA_ADVISORY_MAX_AGE_DAYS"),
    };
    TimeDelta::try_days(max_age_days)
        .filter(|age| *age >= TimeDelta::zero())
        .context("HYA_ADVISORY_MAX_AGE_DAYS must be a non-negative duration in days")
}

fn check_freshness(
    generated_at: DateTime<FixedOffset>,
    now: DateTime<Utc>,
    max_age: TimeDelta,
) -> anyhow::Result<()> {
    let age = now.signed_duration_since(generated_at);
    anyhow::ensure!(
        age <= max_age,
        "signed advisories are stale: {generated_at}"
    );
    anyhow::ensure!(
        age >= -TimeDelta::minutes(10),
        "signed advisories are in the future: {generated_at}"
    );
    Ok(())
}

pub(super) fn sigstore_sidecar(url: &Url) -> Url {
    let mut sidecar = url.clone();
    sidecar.set_path(&format!("{}.sigstore.json", url.path()));
    sidecar
}

pub(super) fn default_discovery(name: String, protocol: u32) -> RegistryDiscovery {
    RegistryDiscovery {
        protocol_version: protocol,
        name,
        display_name: None,
        index_url: format!("v{protocol}/index.json"),
        bundle_url_template: format!("v{protocol}/bundles/{{publisher}}/{{name}}.json"),
        profile_url_template: Some(format!("v{protocol}/profiles/{{name}}.json")),
        abi_url_template: Some(format!("v{protocol}/abi/{{abi_digest}}.json")),
        advisories_url: None,
        search_api_url: None,
    }
}

fn version(version: u32, expected: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        version == expected,
        "unsupported registry schema version {version}"
    );
    Ok(())
}

fn decode_versioned<T: DeserializeOwned, V1: DeserializeOwned>(
    url: &Url,
    bytes: &[u8],
    protocol: u32,
) -> anyhow::Result<T> {
    if protocol == 1 {
        // Validate against the original strict schema before adapting to the shared view.
        decode::<V1>(url, bytes)?;
    }
    decode(url, bytes)
}

fn decode<T: DeserializeOwned>(url: &Url, bytes: &[u8]) -> anyhow::Result<T> {
    serde_json::from_slice(bytes).with_context(|| format!("decode registry document {url}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn registry_v1_rejects_unknown_fields_while_v2_accepts_them() {
        let url = Url::parse("file:///registry/index.json").unwrap();
        let bytes =
            br#"{"schema_version":1,"generated_at":"","profiles":[],"bundles":[],"extra":true}"#;
        let error =
            decode_versioned::<RegistryIndex, v1::RegistryIndex>(&url, bytes, 1).unwrap_err();
        assert!(format!("{error:#}").contains("unknown field `extra`"));
        let bytes =
            br#"{"schema_version":2,"generated_at":"","profiles":[],"bundles":[],"extra":true}"#;
        assert!(decode_versioned::<RegistryIndex, v1::RegistryIndex>(&url, bytes, 2).is_ok());
    }

    #[tokio::test]
    async fn warns_when_discovery_falls_back_to_registry_v1() {
        const CHILD: &str = "HYA_TEST_REGISTRY_V1_WARNING_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let root = tempfile::tempdir().unwrap();
            let url = Url::from_directory_path(root.path()).unwrap();
            let client = RegistryClient::new(RegistryEntry {
                name: "legacy-fixture".into(),
                url: url.into(),
            })
            .unwrap();
            assert_eq!(client.discovery().await.unwrap().protocol_version, 1);
            client.discovery().await.unwrap();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "registry::client::tests::warns_when_discovery_falls_back_to_registry_v1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr
                .matches("registry legacy-fixture uses deprecated Registry v1")
                .count(),
            1,
            "{stderr}"
        );
    }

    #[test]
    fn remote_advisory_timestamp_must_be_current() {
        let now = DateTime::parse_from_rfc3339("2026-11-30T01:00:00Z")
            .unwrap()
            .to_utc();
        let max_age = TimeDelta::days(30);
        for (timestamp, expected) in [
            ("2026-10-31T00:59:59Z", Some("stale")),
            ("2026-11-30T01:10:01Z", Some("future")),
            ("2026-11-30T02:10:00+01:00", None),
        ] {
            let generated_at = DateTime::parse_from_rfc3339(timestamp).unwrap();
            let result = check_freshness(generated_at, now, max_age);
            match expected {
                Some(message) => assert!(result.unwrap_err().to_string().contains(message)),
                None => result.unwrap(),
            }
        }
    }

    #[test]
    fn https_registry_rejects_non_https_urls() {
        let client = RegistryClient::new(RegistryEntry {
            name: "community".into(),
            url: "https://registry.example.com".into(),
        })
        .unwrap();
        for forbidden in [
            "http://127.0.0.1:8080/x",
            "http://[::1]:8080/x",
            "http://localhost:8080/x",
            "file:///etc/passwd",
        ] {
            let err = client.url(forbidden).unwrap_err();
            assert!(
                err.to_string().contains("non-HTTPS") || err.to_string().contains("local files"),
                "expected rejection for {forbidden}, got: {err}"
            );
        }
        assert_eq!(
            client.url("v1/index.json").unwrap().as_str(),
            "https://registry.example.com/v1/index.json"
        );
        assert_eq!(
            client
                .url("https://cdn.example.com/a.hyabundle")
                .unwrap()
                .as_str(),
            "https://cdn.example.com/a.hyabundle"
        );
    }

    #[test]
    fn third_party_https_registry_allows_unsigned_advisories_when_not_required() {
        let url = Url::parse("https://community.example.com/v1/advisories.json").unwrap();
        let bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "generated_at": "2026-11-30T00:00:00Z",
            "advisories": [{
                "bundle_id": "acme/demo",
                "version": "1.0.0",
                "sha256": "a".repeat(64),
                "severity": "high",
                "reason": "test yank"
            }]
        }))
        .unwrap();
        let list = decode_unsigned_advisories(&url, &bytes, false).unwrap();
        assert_eq!(list.advisories.len(), 1);

        let err = decode_unsigned_advisories(&url, &bytes, true).unwrap_err();
        assert!(
            err.to_string().contains("require a Sigstore bundle"),
            "{err}"
        );

        let official = RegistryClient::new(RegistryEntry {
            name: "official".into(),
            url: "https://registry.example.com".into(),
        })
        .unwrap();
        assert!(official.is_official());
        let community = RegistryClient::new(RegistryEntry {
            name: "community".into(),
            url: "https://community.example.com".into(),
        })
        .unwrap();
        assert!(!community.is_official());
    }

    #[test]
    fn hya_cache_dir_honors_hya_home() {
        use std::ffi::OsStr;

        let dir = hya_cache_dir_from(
            Some(OsStr::new("/tmp/custom-hya-home")),
            Some(OsStr::new("/tmp/xdg-cache")),
            Some(OsStr::new("/home/tester")),
        )
        .unwrap();
        assert_eq!(dir, PathBuf::from("/tmp/custom-hya-home/cache"));

        let fallback_xdg = hya_cache_dir_from(
            Some(OsStr::new("")),
            Some(OsStr::new("/tmp/xdg-cache")),
            Some(OsStr::new("/home/tester")),
        )
        .unwrap();
        assert_eq!(fallback_xdg, PathBuf::from("/tmp/xdg-cache/hya"));

        let fallback_home =
            hya_cache_dir_from(None, None, Some(OsStr::new("/home/tester"))).unwrap();
        assert_eq!(fallback_home, PathBuf::from("/home/tester/.cache/hya"));

        assert!(hya_cache_dir_from(None, None, None).is_err());
    }
}
