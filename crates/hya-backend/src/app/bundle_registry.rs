//! Durable installed-bundle registry (separate SQLite DB from the session store).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::bundle::{
    Bundle, BundleCatalog, CliCommand, PreparedCatalog, PreparedRuntimeKind, TrustTier,
    inspect_public_package_prepared_only,
};
use crate::bundle_trust::{BundleVerifier, OfficialPolicy};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, Sqlite, Transaction};

const SCHEMA_VERSION: i64 = 4;
const NATIVE_ABI_MAJOR: i64 = 3;
const BUNDLE_MIGRATIONS: crate::store::EmbeddedMigrations = &[
    (
        1,
        "init",
        include_str!("../../bundle_migrations/0001_init.sql"),
    ),
    (
        2,
        "disabled",
        include_str!("../../bundle_migrations/0002_disabled.sql"),
    ),
    (
        3,
        "trust",
        include_str!("../../bundle_migrations/0003_trust.sql"),
    ),
    (
        4,
        "fastpath cache",
        include_str!("../../bundle_migrations/0004_fastpath_cache.sql"),
    ),
];

const INSTALLED_ROWS: &str = "SELECT bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at, trust_tier, archive_sha256, sigstore_bundle_json, signed_archive FROM installed_bundle ORDER BY bundle_id COLLATE BINARY";
const INSTALLED_ROW_BY_ID: &str = "SELECT bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at, trust_tier, archive_sha256, sigstore_bundle_json, signed_archive FROM installed_bundle WHERE bundle_id = ?";
const INSTALLED_ROW_NO_ARCHIVE_BY_ID: &str = "SELECT bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at, trust_tier, archive_sha256, sigstore_bundle_json, length(signed_archive) AS archive_len FROM installed_bundle WHERE bundle_id = ?";
const SNAPSHOT_ROWS: &str = "SELECT ib.bundle_id, ib.version, ib.publisher, ib.source_digest, ib.prepared_digest, ib.prepared_bytes, ib.installed_at, ib.trust_tier, ib.archive_sha256, ib.sigstore_bundle_json, length(ib.prepared_bytes) AS prepared_len, c.version AS cache_version, c.publisher AS cache_publisher, c.source_digest AS cache_source_digest, c.prepared_digest AS cache_prepared_digest, c.prepared_len AS cache_prepared_len, c.format_version AS cache_format_version FROM installed_bundle ib LEFT JOIN bundle_fast_cache c ON c.bundle_id = ib.bundle_id ORDER BY ib.bundle_id COLLATE BINARY";
const FAST_CATALOG_ROWS: &str = "SELECT ib.bundle_id, ib.version, ib.publisher, ib.source_digest, ib.prepared_digest, length(ib.prepared_bytes) AS prepared_len, length(ib.signed_archive) AS archive_len, c.version AS cache_version, c.publisher AS cache_publisher, c.source_digest AS cache_source_digest, c.prepared_digest AS cache_prepared_digest, c.prepared_len AS cache_prepared_len, c.archive_len AS cache_archive_len, c.claimed_trust_tier AS cache_claimed_trust_tier, c.verified_trust_tier AS cache_verified_trust_tier, c.archive_sha256 AS cache_archive_sha256, c.policy_digest AS cache_policy_digest, c.root_digest AS cache_root_digest, c.format_version AS cache_format_version, c.manifest_bytes AS cache_manifest_bytes, c.native_sha256 AS cache_native_sha256, c.native_size AS cache_native_size, c.native_mtime_secs AS cache_native_mtime_secs, c.native_mtime_nanos AS cache_native_mtime_nanos, c.native_ino AS cache_native_ino FROM installed_bundle ib LEFT JOIN bundle_fast_cache c ON c.bundle_id = ib.bundle_id ORDER BY ib.bundle_id COLLATE BINARY";
const FAST_CLI_ROWS: &str = "SELECT ib.bundle_id, ib.version, ib.publisher, ib.source_digest, ib.prepared_digest, length(ib.prepared_bytes) AS prepared_len, length(ib.signed_archive) AS archive_len, c.version AS cache_version, c.publisher AS cache_publisher, c.source_digest AS cache_source_digest, c.prepared_digest AS cache_prepared_digest, c.prepared_len AS cache_prepared_len, c.archive_len AS cache_archive_len, c.claimed_trust_tier AS cache_claimed_trust_tier, c.verified_trust_tier AS cache_verified_trust_tier, c.archive_sha256 AS cache_archive_sha256, c.policy_digest AS cache_policy_digest, c.root_digest AS cache_root_digest, c.format_version AS cache_format_version, c.cli_json AS cache_cli_json, c.requires_json AS cache_requires_json, c.overrides AS cache_overrides FROM installed_bundle ib LEFT JOIN bundle_fast_cache c ON c.bundle_id = ib.bundle_id ORDER BY ib.bundle_id COLLATE BINARY";
const PLAN_STATE_ROWS: &str = "SELECT ib.bundle_id, ib.version, ib.publisher, ib.source_digest, ib.prepared_digest, length(ib.prepared_bytes) AS prepared_len, length(ib.signed_archive) AS archive_len, c.version AS cache_version, c.publisher AS cache_publisher, c.source_digest AS cache_source_digest, c.prepared_digest AS cache_prepared_digest, c.prepared_len AS cache_prepared_len, c.archive_len AS cache_archive_len, c.claimed_trust_tier AS cache_claimed_trust_tier, c.archive_sha256 AS cache_archive_sha256, c.sigstore_sha256 AS cache_sigstore_sha256, c.format_version AS cache_format_version, c.manifest_bytes AS cache_manifest_bytes FROM installed_bundle ib LEFT JOIN bundle_fast_cache c ON c.bundle_id = ib.bundle_id ORDER BY ib.bundle_id COLLATE BINARY";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceInstallPolicy {
    DenyConflicts,
    UpgradeNativeAbi,
    OverwriteConflicts,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BundleInstallAction {
    Install,
    Replace { installed_version: String },
    Unchanged,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InstallScope {
    User,
    Project,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BundleInstallOutcome {
    Installed { generation: u64 },
    Replaced { generation: u64 },
    Unchanged { generation: u64 },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BundleUninstallOutcome {
    Removed { generation: u64 },
}
#[derive(Clone, thiserror::Error, Debug)]
pub enum BundleRegistryError {
    #[error("sqlite: {0}")]
    Sqlite(#[source] Arc<sqlx::Error>),
    #[error("migrate: {0}")]
    Migrate(#[source] Arc<sqlx::migrate::MigrateError>),
    #[error("bundle: {0}")]
    Bundle(#[from] crate::bundle::BundleError),
    #[error("bundle registry data: {0}")]
    BundleRegistryData(String),
    #[error("BUNDLE_REGISTRY_CORRUPT: bundle {bundle_id} stored prepared catalog is corrupt")]
    BundleRegistryCorrupt { bundle_id: String },
    #[error("BUNDLE_REGISTRY_BUSY: bundle registry writer is busy")]
    BundleRegistryBusy,
    #[error("BUNDLE_NOT_FOUND: bundle {bundle_id} is not installed")]
    BundleNotFound { bundle_id: String },
    #[error("BUNDLE_CONTENT_CONFLICT: bundle {bundle_id} version {version} has different content")]
    BundleContentConflict { bundle_id: String, version: String },
    #[error(
        "NAMESPACE_CONFLICT: namespace {namespace} is owned by {existing_bundle_id}; incoming bundle {incoming_bundle_id} requires an explicit overwrite"
    )]
    NamespaceConflict {
        namespace: String,
        existing_bundle_id: String,
        incoming_bundle_id: String,
    },
    #[error(
        "BUNDLE_DOWNGRADE_REQUIRED: bundle {bundle_id} is installed at {installed_version}; installing {incoming_version} requires an explicit overwrite"
    )]
    BundleDowngradeRequired {
        bundle_id: String,
        installed_version: String,
        incoming_version: String,
    },
    #[error(
        "BUNDLE_AGENT_ID_RESERVED: bundle {bundle_id} declares agent {agent_id}, which is a reserved built-in agent id"
    )]
    BundleAgentIdReserved { bundle_id: String, agent_id: String },
}
impl From<sqlx::Error> for BundleRegistryError {
    fn from(e: sqlx::Error) -> Self {
        Self::Sqlite(Arc::new(e))
    }
}
impl From<sqlx::migrate::MigrateError> for BundleRegistryError {
    fn from(e: sqlx::migrate::MigrateError) -> Self {
        Self::Migrate(Arc::new(e))
    }
}

macro_rules! reg_structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fvis:vis $f:ident: $t:ty),* $(,)? })*) => {
        $( #[derive(Debug)] $(#[$m])* $vis struct $n { $($fvis $f: $t,)* } )*
    };
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ProvenanceArchive {
    Inline(Vec<u8>),
    Externalized { dir: PathBuf, len: usize },
}

reg_structs! {
    #[derive(Clone, Eq, PartialEq)] pub struct BundleInstallPlan { pub action: BundleInstallAction, pub displaced: Vec<String> }
    #[derive(Clone)] pub struct BundleRegistry { pool: sqlx::SqlitePool, native_cache_dir: PathBuf, archive_cache_dir: Option<PathBuf> }
    #[derive(Clone, Eq, PartialEq)] pub struct BundleRegistrySnapshot { pub generation: u64, pub bundles: Vec<BundleRegistryRecord>, pub unreadable: Vec<UnreadableBundleRegistryRecord> }
    #[derive(Clone, Eq, PartialEq)] pub struct UnreadableBundleRegistryRecord { pub bundle_id: String, pub version: String, pub publisher: String, pub error: String }
    #[derive(Clone, Eq, PartialEq)] pub struct BundleRegistryRecord {
        pub bundle_id: String, pub version: String, pub publisher: String, pub source_digest: [u8; 32],
        pub trust_tier: TrustTier, pub archive_sha256: Option<[u8; 32]>, pub sigstore_bundle_json: Option<String>,
        signed_archive: Option<Vec<u8>>, pub prepared_digest: String, pub prepared_bytes: Vec<u8>, pub installed_at: i64,
    }
    #[derive(Clone, Eq, PartialEq)] pub(crate) struct BundleInstallProvenance {
        archive: ProvenanceArchive, archive_sha256: [u8; 32], sigstore_bundle_json: String,
        trust_tier: TrustTier, root_digest: [u8; 32], verified_prepared_digest: Option<String>,
    }
    pub struct LoadedBundleRegistrySnapshot { pub generation: u64, pub bundles: Vec<LoadedBundleRegistryRecord>, pub unreadable: Vec<UnreadableBundleRegistryRecord> }
    pub struct LoadedBundleRegistryRecord { pub record: BundleRegistryRecord, pub trust_tier: TrustTier, pub prepared: PreparedCatalog }
    #[derive(Clone, Eq, PartialEq)] pub struct BundleInstallCandidate { pub source_digest: [u8; 32], pub prepared_digest: String, pub prepared_bytes: Vec<u8>, pub installed_at: i64 }
    #[derive(Clone)] pub(crate) struct VerifiedInstallCandidate {
        pub(crate) candidate: BundleInstallCandidate,
        stripped_bundle: Bundle,
        pre_extracted_native: Option<(PathBuf, ExtractedNativeMeta)>,
    }
    #[derive(Clone)] pub(crate) struct BundleCliCacheEntry { pub(crate) bundle_id: String, pub(crate) overrides: Option<String>, pub(crate) requires: Vec<String>, pub(crate) cli: Vec<CliCommand> }
    #[derive(Clone, Eq, PartialEq)] pub(crate) struct InstalledBundleSummary {
        pub(crate) bundle_id: String, pub(crate) version: String, pub(crate) publisher: String,
        pub(crate) source_digest: [u8; 32], pub(crate) prepared_digest: String,
        pub(crate) trust_tier: TrustTier, pub(crate) archive_sha256: Option<[u8; 32]>,
        pub(crate) native_abi_major: Option<u32>, pub(crate) bundle: Bundle,
    }
}

pub(crate) struct StagedNativeAbi {
    pool: sqlx::SqlitePool,
    transaction: Transaction<'static, Sqlite>,
    rollback: NativeAbiRollback,
}
#[must_use]
pub(crate) struct NativeAbiRollback {
    generation: u64,
    previous: Vec<BundleRegistryRecord>,
}

struct ValidatedInstallItem {
    full_bundle: Option<Bundle>,
    stripped: Bundle,
    pre_extracted_native: Option<(PathBuf, ExtractedNativeMeta)>,
    cand: BundleInstallCandidate,
    prov: Option<BundleInstallProvenance>,
}

#[derive(Clone, Debug)]
struct ExtractedNativeMeta {
    sha256: String,
    size: i64,
    mtime_secs: i64,
    mtime_nanos: i64,
    ino: i64,
}

#[derive(Clone, Debug)]
struct FastCacheEntry {
    bundle_id: String,
    version: String,
    publisher: String,
    source_digest: [u8; 32],
    prepared_digest: String,
    prepared_len: i64,
    archive_len: Option<i64>,
    claimed_trust_tier: TrustTier,
    verified_trust_tier: TrustTier,
    archive_sha256: Option<[u8; 32]>,
    sigstore_sha256: Option<[u8; 32]>,
    policy_digest: Option<[u8; 32]>,
    root_digest: Option<[u8; 32]>,
    format_version: i64,
    manifest_bytes: Vec<u8>,
    cli_json: Vec<u8>,
    requires_json: Vec<u8>,
    overrides: Option<String>,
    native: Option<ExtractedNativeMeta>,
}

enum VerifiedRowOutcome {
    Readable {
        bundle_id: String,
        catalog: PreparedCatalog,
        source_digest: [u8; 32],
        verified_tier: TrustTier,
        archive_sha256: Option<[u8; 32]>,
        cache_entry: Option<Box<FastCacheEntry>>,
    },
    Unreadable(UnreadableBundleRegistryRecord),
}

struct PlanStateRow {
    bundle_id: String,
    #[allow(dead_code)]
    version: String,
    #[allow(dead_code)]
    publisher: String,
    source_digest: [u8; 32],
    prepared_digest: String,
    prepared_len: i64,
    archive_len: Option<i64>,
    trust_tier: TrustTier,
    archive_sha256: Option<[u8; 32]>,
    sigstore_sha256: Option<[u8; 32]>,
    bundle: Bundle,
}

struct LightweightPlanState {
    generation: u64,
    bundles: BTreeMap<String, PlanStateRow>,
    unreadable: BTreeMap<String, UnreadableBundleRegistryRecord>,
}

pub(crate) const fn trust_tier_label(t: TrustTier) -> &'static str {
    match t {
        TrustTier::Official => "official",
        TrustTier::Verified => "verified",
        TrustTier::Local => "local",
    }
}

fn parse_trust_tier_label(label: &str) -> Option<TrustTier> {
    match label {
        "official" => Some(TrustTier::Official),
        "verified" => Some(TrustTier::Verified),
        "local" => Some(TrustTier::Local),
        _ => None,
    }
}

impl BundleRegistryRecord {
    #[allow(dead_code)]
    pub(crate) fn verify_stored_trust(&self, v: &BundleVerifier, p: &OfficialPolicy) -> TrustTier {
        self.verify_stored_trust_in(None, v, p)
    }

    pub(crate) fn verify_stored_trust_in(
        &self,
        archive_cache_dir: Option<&Path>,
        v: &BundleVerifier,
        p: &OfficialPolicy,
    ) -> TrustTier {
        if self.trust_tier != TrustTier::Official {
            return self.trust_tier;
        }
        let (Some(dig), Some(sig)) = (self.archive_sha256, self.sigstore_bundle_json.as_deref())
        else {
            return TrustTier::Local;
        };
        if dig != self.source_digest {
            return TrustTier::Local;
        }
        let arch: Cow<'_, [u8]> = if let Some(inline) = self.signed_archive.as_deref() {
            Cow::Borrowed(inline)
        } else if let Some(dir) = archive_cache_dir {
            match load_signed_archive(dir, &dig) {
                Ok(bytes) => Cow::Owned(bytes),
                Err(_) => return TrustTier::Local,
            }
        } else {
            return TrustTier::Local;
        };
        if arch.len() <= crate::bundle::PUBLIC_PACKAGE_MAX_BYTES
            && dig == <[u8; 32]>::from(Sha256::digest(&arch))
            && v.verify_artifact_bundle(dig, sig, p).is_ok()
            && inspect_public_package_prepared_only(&arch)
                .is_ok_and(|p| p.bytes() == self.prepared_bytes)
        {
            TrustTier::Official
        } else {
            TrustTier::Local
        }
    }
}

impl BundleInstallProvenance {
    pub(crate) fn verify(archive: Vec<u8>, sig: String) -> anyhow::Result<Self> {
        Self::verify_inner(archive, None, sig)
    }

    pub(crate) fn verify_expected_sha256(
        archive: Vec<u8>,
        expected_sha256: [u8; 32],
        sig: String,
    ) -> anyhow::Result<Self> {
        Self::verify_inner(archive, Some(expected_sha256), sig)
    }

    fn verify_inner(
        archive: Vec<u8>,
        expected_sha256: Option<[u8; 32]>,
        sig: String,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            archive.len() <= crate::bundle::PUBLIC_PACKAGE_MAX_BYTES,
            "signed bundle exceeds the archive size limit"
        );
        let sha: [u8; 32] = Sha256::digest(&archive).into();
        if let Some(expected) = expected_sha256 {
            anyhow::ensure!(sha == expected, "archive SHA-256 mismatch");
        }
        let (verifier, root_digest) = cached_bundle_verifier()?;
        verifier.verify_artifact_bundle(sha, &sig, &OfficialPolicy::hya_official_bundles())?;
        Ok(Self {
            archive: ProvenanceArchive::Inline(archive),
            archive_sha256: sha,
            sigstore_bundle_json: sig,
            trust_tier: TrustTier::Official,
            root_digest,
            verified_prepared_digest: None,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn verify_with_verified_prepared(
        archive: Vec<u8>,
        sig: String,
        prepared_digest: String,
    ) -> anyhow::Result<Self> {
        let mut proof = Self::verify(archive, sig)?;
        proof.verified_prepared_digest = Some(prepared_digest);
        Ok(proof)
    }

    pub(crate) fn with_verified_prepared_digest(mut self, prepared_digest: String) -> Self {
        self.verified_prepared_digest = Some(prepared_digest);
        self
    }

    pub(crate) fn archive_bytes(&self) -> Option<&[u8]> {
        match &self.archive {
            ProvenanceArchive::Inline(bytes) => Some(bytes),
            ProvenanceArchive::Externalized { .. } => None,
        }
    }

    pub(crate) fn archive_len(&self) -> usize {
        match &self.archive {
            ProvenanceArchive::Inline(bytes) => bytes.len(),
            ProvenanceArchive::Externalized { len, .. } => *len,
        }
    }

    /// Writes the verified signed archive content-addressed to `dir/<sha256>.hyabundle` and drops
    /// the in-memory `Vec<u8>` immediately so multi-bundle installs stay within bounded peak RSS.
    pub(crate) fn externalize_into(&mut self, dir: &Path) -> bool {
        match &self.archive {
            ProvenanceArchive::Externalized { dir: existing, len }
                if existing == dir
                    && verify_external_archive_len(dir, &self.archive_sha256, *len) =>
            {
                true
            }
            ProvenanceArchive::Externalized { .. } => false,
            ProvenanceArchive::Inline(bytes) => {
                match store_signed_archive(dir, &self.archive_sha256, bytes) {
                    Ok(()) => {
                        let len = bytes.len();
                        self.archive = ProvenanceArchive::Externalized {
                            dir: dir.to_path_buf(),
                            len,
                        };
                        true
                    }
                    Err(error) => {
                        tracing::warn!(
                            dir = %dir.display(),
                            error = %error,
                            "failed to pre-externalize signed archive; keeping in memory until commit"
                        );
                        false
                    }
                }
            }
        }
    }

    fn into_archive_for_storage(
        self,
        archive_cache_dir: Option<&Path>,
    ) -> Result<Option<Vec<u8>>, String> {
        match self.archive {
            ProvenanceArchive::Inline(bytes) => Ok(externalize_or_keep_archive(
                archive_cache_dir,
                &self.archive_sha256,
                bytes,
            )),
            ProvenanceArchive::Externalized { dir, len } => {
                if archive_cache_dir == Some(dir.as_path())
                    && verify_external_archive_len(&dir, &self.archive_sha256, len)
                {
                    return Ok(None);
                }
                let bytes = load_signed_archive(&dir, &self.archive_sha256)?;
                if bytes.len() != len || Sha256::digest(&bytes)[..] != self.archive_sha256 {
                    return Err("pre-externalized signed archive changed before commit".into());
                }
                Ok(externalize_or_keep_archive(
                    archive_cache_dir,
                    &self.archive_sha256,
                    bytes,
                ))
            }
        }
    }

    pub(crate) fn archive_sha256(&self) -> [u8; 32] {
        self.archive_sha256
    }

    pub(crate) fn trust_tier(&self) -> TrustTier {
        self.trust_tier
    }
}

impl VerifiedInstallCandidate {
    pub(crate) fn from_prepared(
        source_digest: [u8; 32],
        prepared: &PreparedCatalog,
        files: &[crate::bundle::SourceFile],
        installed_at: i64,
        native_cache_dir: Option<&Path>,
    ) -> Result<Self, BundleRegistryError> {
        let [bundle] = prepared.bundles() else {
            return Err(data_err(
                "install candidate must contain exactly one mutable installed bundle",
            ));
        };
        let pre_extracted_native = match native_cache_dir {
            Some(dir) => match extract_native_library_from_files(dir, bundle, files) {
                Ok(Some(meta)) => Some((dir.to_path_buf(), meta)),
                Ok(None) => None,
                Err(err) => {
                    tracing::warn!(
                        bundle_id = %bundle.identity().id,
                        error = %err,
                        "failed to pre-extract native library from package files; will retry at install"
                    );
                    None
                }
            },
            None => None,
        };
        let stripped_bundle = crate::bundle::without_native_library_payload(bundle);
        let candidate = BundleInstallCandidate {
            source_digest,
            prepared_digest: prepared.digest().to_owned(),
            prepared_bytes: prepared.bytes().to_vec(),
            installed_at,
        };
        Ok(Self {
            candidate,
            stripped_bundle,
            pre_extracted_native,
        })
    }
}

impl StagedNativeAbi {
    pub(crate) async fn commit(self) -> Result<NativeAbiRollback, BundleRegistryError> {
        self.transaction.commit().await?;
        checkpoint_wal_truncate(&self.pool).await;
        Ok(self.rollback)
    }
}

impl NativeAbiRollback {
    pub(crate) async fn restore(self, reg: &BundleRegistry) -> Result<(), BundleRegistryError> {
        let mut tx = reg.pool.begin_with("BEGIN IMMEDIATE").await?;
        if BundleRegistry::generation_in(&mut tx).await? != self.generation {
            return refuse(
                tx,
                data_err(
                    "installed bundles changed after ABI activation; refusing to overwrite concurrent changes",
                ),
            )
            .await;
        }
        for r in self.previous {
            write_registry_record(&mut tx, r).await?;
        }
        advance_generation(&mut tx, self.generation).await?;
        tx.commit().await?;
        checkpoint_wal_truncate(&reg.pool).await;
        Ok(())
    }
}

impl BundleRegistry {
    pub fn native_cache_dir(&self) -> PathBuf {
        self.native_cache_dir.clone()
    }
    pub(crate) fn archive_cache_dir(&self) -> Option<&Path> {
        self.archive_cache_dir.as_deref()
    }
    pub fn native_library_path(&self, sha: &str) -> Option<PathBuf> {
        crate::bundle::native_library_path_in(&self.native_cache_dir, sha)
    }
    pub async fn connect(path: &str) -> Result<Self, BundleRegistryError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Self::connect_once(path).await {
                Err(e) if setup_busy(&e) && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                res => return res,
            }
        }
    }
    async fn connect_once(path: &str) -> Result<Self, BundleRegistryError> {
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{path}"))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::ZERO);
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(300))
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_with(opts)
            .await?;
        if let Err(e) = Self::migrate(&pool).await {
            pool.close().await;
            return Err(e);
        }
        let native_cache_dir = resolve_native_cache_dir(path);
        let archive_cache_dir = resolve_archive_cache_dir(path);
        #[cfg(unix)]
        crate::tool_loader::register_native_cache_dir(native_cache_dir.clone());
        Ok(Self {
            pool,
            native_cache_dir,
            archive_cache_dir,
        })
    }
    pub async fn cached_native_descriptors(
        &self,
    ) -> Result<BTreeMap<String, Vec<u8>>, BundleRegistryError> {
        let rows = sqlx::query("SELECT d.prepared_digest, d.describe_pb FROM bundle_native_descriptor d JOIN installed_bundle ib ON ib.bundle_id = d.bundle_id WHERE d.prepared_digest = ib.prepared_digest AND d.abi_major = ? AND d.host_version = ?").bind(NATIVE_ABI_MAJOR).bind(crate::version::VERSION).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|r| Ok((r.try_get("prepared_digest")?, r.try_get("describe_pb")?)))
            .collect()
    }
    pub async fn cached_native_descriptor(
        &self,
        id: &str,
        dig: &str,
    ) -> Result<Option<Vec<u8>>, BundleRegistryError> {
        let row = sqlx::query("SELECT d.describe_pb FROM bundle_native_descriptor d JOIN installed_bundle ib ON ib.bundle_id = d.bundle_id WHERE d.bundle_id = ? AND d.prepared_digest = ? AND ib.prepared_digest = ? AND d.abi_major = ? AND d.host_version = ?").bind(id).bind(dig).bind(dig).bind(NATIVE_ABI_MAJOR).bind(crate::version::VERSION).fetch_optional(&self.pool).await?;
        row.map(|r| r.try_get("describe_pb").map_err(Into::into))
            .transpose()
    }
    pub async fn store_native_descriptor(
        &self,
        id: &str,
        dig: &str,
        pb: &[u8],
    ) -> Result<(), BundleRegistryError> {
        self.store_native_descriptors(&[(id, dig, pb)]).await
    }
    pub async fn store_native_descriptors(
        &self,
        entries: &[(&str, &str, &[u8])],
    ) -> Result<(), BundleRegistryError> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut tx = begin_immediate(&self.pool).await?;
        for &(id, dig, pb) in entries {
            sqlx::query("INSERT INTO bundle_native_descriptor (bundle_id, prepared_digest, abi_major, host_version, describe_pb) SELECT ib.bundle_id, ib.prepared_digest, ?, ?, ? FROM installed_bundle ib WHERE ib.bundle_id = ? AND ib.prepared_digest = ? ON CONFLICT(bundle_id) DO UPDATE SET prepared_digest = excluded.prepared_digest, abi_major = excluded.abi_major, host_version = excluded.host_version, describe_pb = excluded.describe_pb").bind(NATIVE_ABI_MAJOR).bind(crate::version::VERSION).bind(pb).bind(id).bind(dig).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        checkpoint_wal_truncate(&self.pool).await;
        Ok(())
    }
    pub async fn generation(&self) -> Result<u64, BundleRegistryError> {
        decode_generation(
            sqlx::query_scalar(
                "SELECT generation FROM bundle_registry_generation WHERE singleton = 1",
            )
            .fetch_one(&self.pool)
            .await?,
        )
    }
    pub async fn disabled_bundle_ids(&self) -> Result<BTreeSet<String>, BundleRegistryError> {
        sqlx::query("SELECT bundle_id FROM bundle_disabled ORDER BY bundle_id")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.try_get("bundle_id").map_err(Into::into))
            .collect()
    }
    pub async fn set_bundle_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<u64, BundleRegistryError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let cur = Self::generation_in(&mut tx).await?;
        let sql = if enabled {
            "DELETE FROM bundle_disabled WHERE bundle_id = ?"
        } else {
            "INSERT OR IGNORE INTO bundle_disabled(bundle_id) VALUES (?)"
        };
        let g = if sqlx::query(sql)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            != 0
        {
            advance_generation(&mut tx, cur).await?
        } else {
            cur
        };
        tx.commit().await?;
        checkpoint_wal_truncate(&self.pool).await;
        Ok(g)
    }

    pub(crate) async fn installed_summaries(
        &self,
    ) -> Result<(u64, BTreeMap<String, InstalledBundleSummary>), BundleRegistryError> {
        let mut tx = self.pool.begin().await?;
        let generation = Self::generation_in(&mut tx).await?;
        let policy = OfficialPolicy::hya_official_bundles();
        let policy_digest = policy.digest();
        let current_root_digest = bundle_trusted_root_digest().ok();
        let rows = sqlx::query(FAST_CATALOG_ROWS).fetch_all(&mut *tx).await?;

        let mut summaries = BTreeMap::new();
        let mut missed_ids = Vec::new();
        for row in rows {
            let bundle_id: String = row.try_get("bundle_id")?;
            if let Some(summary) = try_decode_fast_summary_row(
                &row,
                &bundle_id,
                self.archive_cache_dir.as_deref(),
                &policy_digest,
                current_root_digest.as_ref(),
            )? {
                summaries.insert(bundle_id, summary);
            } else {
                missed_ids.push(bundle_id);
            }
        }

        let mut missed_records = Vec::with_capacity(missed_ids.len());
        for bundle_id in &missed_ids {
            if let Some(row) = sqlx::query(INSTALLED_ROW_BY_ID)
                .bind(bundle_id)
                .fetch_optional(&mut *tx)
                .await?
            {
                missed_records.push(record_from_row(&row)?);
            }
        }
        tx.commit().await?;

        if missed_records.is_empty() {
            return Ok((generation, summaries));
        }

        let verified = verify_records_parallel(
            missed_records,
            self.native_cache_dir.clone(),
            self.archive_cache_dir.clone(),
            policy,
        )
        .await?;

        let mut backfill = Vec::new();
        for item in verified {
            if let VerifiedRowOutcome::Readable {
                bundle_id,
                catalog,
                source_digest,
                verified_tier,
                archive_sha256,
                cache_entry,
            } = item
            {
                if let Some(entry) = cache_entry {
                    backfill.push(*entry);
                }
                let bundle = catalog.bundles()[0].clone();
                let id = bundle.identity();
                let abi = native_abi_major(&bundle);
                summaries.insert(
                    bundle_id.clone(),
                    InstalledBundleSummary {
                        bundle_id,
                        version: id.version.clone(),
                        publisher: id.publisher.clone(),
                        source_digest,
                        prepared_digest: catalog.digest().to_owned(),
                        trust_tier: verified_tier,
                        archive_sha256,
                        native_abi_major: abi,
                        bundle,
                    },
                );
            }
        }

        if !backfill.is_empty() {
            self.persist_fast_cache_entries_best_effort(&backfill).await;
        }

        Ok((generation, summaries))
    }

    pub async fn snapshot(&self) -> Result<BundleRegistrySnapshot, BundleRegistryError> {
        let mut tx = self.pool.begin().await?;
        let generation = Self::generation_in(&mut tx).await?;
        let rows = sqlx::query(SNAPSHOT_ROWS).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let (mut bundles, mut unreadable) = (Vec::with_capacity(rows.len()), Vec::new());
        for row in rows {
            let record = record_from_row_without_archive(&row)?;
            let cache_valid = snapshot_cache_matches(&row, &record)?;
            if cache_valid {
                bundles.push(record);
            } else {
                match decode_record(&record) {
                    Ok(_) => bundles.push(record),
                    Err(e) => unreadable.push(unreadable_record_ref(&record, &e)),
                }
            }
        }
        Ok(BundleRegistrySnapshot {
            generation,
            bundles,
            unreadable,
        })
    }

    pub async fn snapshot_with_catalogs(
        &self,
    ) -> Result<LoadedBundleRegistrySnapshot, BundleRegistryError> {
        let mut tx = self.pool.begin().await?;
        let mut snap = Self::snapshot_from_transaction(&mut tx).await?;
        tx.commit().await?;
        let off: Vec<usize> = snap
            .bundles
            .iter()
            .enumerate()
            .filter_map(|(i, b)| (b.record.trust_tier == TrustTier::Official).then_some(i))
            .collect();
        if !off.is_empty() {
            let (pol, ver) = (
                OfficialPolicy::hya_official_bundles(),
                cached_bundle_verifier().ok().map(|(v, _)| v),
            );
            match ver {
                None => {
                    for i in off {
                        snap.bundles[i].trust_tier = TrustTier::Local;
                        snap.bundles[i]
                            .prepared
                            .set_verified_trust(TrustTier::Local);
                    }
                }
                Some(v) => {
                    let archive_dir = self.archive_cache_dir.clone();
                    snap = tokio::task::spawn_blocking(move || {
                        let workers = off.len().min(parallel_verify_workers());
                        if workers <= 1 {
                            for i in off {
                                let t = snap.bundles[i].record.verify_stored_trust_in(
                                    archive_dir.as_deref(),
                                    &v,
                                    &pol,
                                );
                                snap.bundles[i].trust_tier = t;
                                snap.bundles[i].prepared.set_verified_trust(t);
                            }
                        } else {
                            let next = AtomicUsize::new(0);
                            let tiers: Vec<std::sync::Mutex<TrustTier>> = (0..off.len())
                                .map(|_| std::sync::Mutex::new(TrustTier::Local))
                                .collect();
                            std::thread::scope(|scope| {
                                for _ in 0..workers {
                                    let next = &next;
                                    let off = &off;
                                    let tiers = &tiers;
                                    let bundles = &snap.bundles;
                                    let v = &v;
                                    let pol = &pol;
                                    let archive_dir = archive_dir.as_deref();
                                    scope.spawn(move || {
                                        loop {
                                            let pos = next.fetch_add(1, Ordering::Relaxed);
                                            let Some(&idx) = off.get(pos) else {
                                                break;
                                            };
                                            let t = bundles[idx].record.verify_stored_trust_in(
                                                archive_dir,
                                                v,
                                                pol,
                                            );
                                            *tiers[pos].lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = t;
                                        }
                                    });
                                }
                            });
                            for (pos, &idx) in off.iter().enumerate() {
                                let t = *tiers[pos]
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                snap.bundles[idx].trust_tier = t;
                                snap.bundles[idx].prepared.set_verified_trust(t);
                            }
                        }
                        snap
                    })
                    .await
                    .map_err(|e| data_err(format!("bundle verification worker failed: {e}")))?
                }
            }
        }
        Ok(snap)
    }

    pub async fn install(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        cand: BundleInstallCandidate,
    ) -> Result<BundleInstallOutcome, BundleRegistryError> {
        self.install_with_provenance(resv, pol, cand, None).await
    }

    pub(crate) async fn install_with_provenance(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        cand: BundleInstallCandidate,
        prov: Option<BundleInstallProvenance>,
    ) -> Result<BundleInstallOutcome, BundleRegistryError> {
        let mut outcomes = self
            .install_batch_with_provenance(resv, pol, vec![(cand, prov)])
            .await?;
        outcomes
            .pop()
            .ok_or_else(|| data_err("install batch returned no outcome"))
    }

    pub(crate) async fn plan_install_batch(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        cands: &[BundleInstallCandidate],
    ) -> Result<Vec<BundleInstallPlan>, BundleRegistryError> {
        if cands.is_empty() {
            return Ok(Vec::new());
        }
        let mut decoded = Vec::with_capacity(cands.len());
        for cand in cands {
            decoded.push(decode_candidate(resv, cand)?);
        }
        let mut tx = self.pool.begin().await?;
        let mut state = Self::load_plan_state_in_tx(&mut tx).await?;
        tx.commit().await?;
        let mut plans = Vec::with_capacity(cands.len());
        for (cand, inc) in cands.iter().zip(decoded) {
            let plan = plan_registry_step(&mut state, pol, &inc, &cand.source_digest)?;
            for loser in &plan.displaced {
                state.bundles.remove(loser);
            }
            if plan.action != BundleInstallAction::Unchanged {
                let id = inc.identity();
                let stripped = crate::bundle::without_native_library_payload(&inc);
                state.bundles.insert(
                    id.id.clone(),
                    PlanStateRow {
                        bundle_id: id.id.clone(),
                        version: id.version.clone(),
                        publisher: id.publisher.clone(),
                        source_digest: cand.source_digest,
                        prepared_digest: cand.prepared_digest.clone(),
                        prepared_len: i64::try_from(cand.prepared_bytes.len()).unwrap_or(0),
                        archive_len: None,
                        trust_tier: TrustTier::Local,
                        archive_sha256: None,
                        sigstore_sha256: None,
                        bundle: stripped,
                    },
                );
            }
            plans.push(plan);
        }
        validate_install_catalog(state.bundles.values().map(|r| &r.bundle), None, &[], None)?;
        Ok(plans)
    }

    pub(crate) async fn plan_install_batch_verified(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        items: &[VerifiedInstallCandidate],
    ) -> Result<Vec<BundleInstallPlan>, BundleRegistryError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        for item in items {
            check_reserved_agents(&item.stripped_bundle, resv)?;
        }
        let mut tx = self.pool.begin().await?;
        let mut state = Self::load_plan_state_in_tx(&mut tx).await?;
        tx.commit().await?;
        let mut plans = Vec::with_capacity(items.len());
        for item in items {
            let inc = &item.stripped_bundle;
            let cand = &item.candidate;
            let plan = plan_registry_step(&mut state, pol, inc, &cand.source_digest)?;
            for loser in &plan.displaced {
                state.bundles.remove(loser);
            }
            if plan.action != BundleInstallAction::Unchanged {
                let id = inc.identity();
                state.bundles.insert(
                    id.id.clone(),
                    PlanStateRow {
                        bundle_id: id.id.clone(),
                        version: id.version.clone(),
                        publisher: id.publisher.clone(),
                        source_digest: cand.source_digest,
                        prepared_digest: cand.prepared_digest.clone(),
                        prepared_len: i64::try_from(cand.prepared_bytes.len()).unwrap_or(0),
                        archive_len: None,
                        trust_tier: TrustTier::Local,
                        archive_sha256: None,
                        sigstore_sha256: None,
                        bundle: inc.clone(),
                    },
                );
            }
            plans.push(plan);
        }
        validate_install_catalog(state.bundles.values().map(|r| &r.bundle), None, &[], None)?;
        Ok(plans)
    }

    pub(crate) async fn install_batch_verified(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        items: Vec<(VerifiedInstallCandidate, Option<BundleInstallProvenance>)>,
    ) -> Result<Vec<BundleInstallOutcome>, BundleRegistryError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut validated = Vec::with_capacity(items.len());
        for (verified, prov) in items {
            check_reserved_agents(&verified.stripped_bundle, resv)?;
            validate_provenance(&verified.candidate, prov.as_ref())?;
            validated.push(ValidatedInstallItem {
                full_bundle: None,
                stripped: verified.stripped_bundle,
                pre_extracted_native: verified.pre_extracted_native,
                cand: verified.candidate,
                prov,
            });
        }
        self.commit_validated_install_batch(pol, validated).await
    }

    pub(crate) async fn install_batch_with_provenance(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        items: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
    ) -> Result<Vec<BundleInstallOutcome>, BundleRegistryError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let resv_owned: Vec<String> = resv.iter().map(|s| (*s).to_owned()).collect();
        let validated: Vec<ValidatedInstallItem> = tokio::task::spawn_blocking(
            move || -> Result<Vec<ValidatedInstallItem>, BundleRegistryError> {
                let resv_refs: Vec<&str> = resv_owned.iter().map(String::as_str).collect();
                let validate_one = |(cand, prov): (
                    BundleInstallCandidate,
                    Option<BundleInstallProvenance>,
                )|
                 -> Result<ValidatedInstallItem, BundleRegistryError> {
                    let inc = decode_candidate(&resv_refs, &cand)?;
                    validate_provenance(&cand, prov.as_ref())?;
                    let stripped = crate::bundle::without_native_library_payload(&inc);
                    Ok(ValidatedInstallItem {
                        full_bundle: Some(inc),
                        stripped,
                        pre_extracted_native: None,
                        cand,
                        prov,
                    })
                };
                let workers = items.len().min(parallel_verify_workers());
                if workers <= 1 {
                    return items.into_iter().map(validate_one).collect();
                }
                type InstallItem = (BundleInstallCandidate, Option<BundleInstallProvenance>);
                let inputs: Vec<std::sync::Mutex<Option<InstallItem>>> = items
                    .into_iter()
                    .map(|it| std::sync::Mutex::new(Some(it)))
                    .collect();
                let outputs: Vec<std::sync::Mutex<Option<Result<_, BundleRegistryError>>>> = (0
                    ..inputs.len())
                    .map(|_| std::sync::Mutex::new(None))
                    .collect();
                let next = AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let next = &next;
                        let inputs = &inputs;
                        let outputs = &outputs;
                        let validate_one = &validate_one;
                        scope.spawn(move || {
                            loop {
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                let Some(slot) = inputs.get(idx) else {
                                    break;
                                };
                                let Some(item) = slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take()
                                else {
                                    continue;
                                };
                                *outputs[idx]
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(validate_one(item));
                            }
                        });
                    }
                });
                outputs
                    .into_iter()
                    .filter_map(|cell| {
                        cell.into_inner()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    })
                    .collect()
            },
        )
        .await
        .map_err(|e| data_err(format!("bundle validation worker failed: {e}")))??;

        self.commit_validated_install_batch(pol, validated).await
    }

    async fn commit_validated_install_batch(
        &self,
        pol: NamespaceInstallPolicy,
        validated: Vec<ValidatedInstallItem>,
    ) -> Result<Vec<BundleInstallOutcome>, BundleRegistryError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let mut state = match Self::load_plan_state_in_tx(&mut tx).await {
            Ok(s) => s,
            Err(e) => return refuse(tx, e).await,
        };
        let initial_generation = state.generation;

        struct PlannedItem {
            full_bundle: Option<Bundle>,
            stripped: Bundle,
            pre_extracted_native: Option<(PathBuf, ExtractedNativeMeta)>,
            cand: BundleInstallCandidate,
            prov: Option<BundleInstallProvenance>,
            plan: BundleInstallPlan,
            needs_write: bool,
        }

        let mut planned = Vec::with_capacity(validated.len());
        let mut write_count = 0usize;
        for item in validated {
            let plan =
                match plan_registry_step(&mut state, pol, &item.stripped, &item.cand.source_digest)
                {
                    Ok(p) => p,
                    Err(e) => return refuse(tx, e).await,
                };
            let bid = &item.stripped.identity().id;
            let unchanged_and_same_prov = plan.action == BundleInstallAction::Unchanged
                && plan.displaced.is_empty()
                && item.prov.as_ref().is_none_or(|p| {
                    state.bundles.get(bid).is_some_and(|existing| {
                        provenance_already_recorded(
                            existing,
                            &item.cand,
                            p,
                            self.archive_cache_dir.as_deref(),
                        )
                    })
                });
            let needs_write = !unchanged_and_same_prov;
            for loser in &plan.displaced {
                state.bundles.remove(loser);
            }
            if needs_write {
                write_count += 1;
                let id = item.stripped.identity();
                let (trust_tier, archive_sha256, sigstore_sha256, archive_len) = match &item.prov {
                    Some(p) => (
                        p.trust_tier,
                        Some(p.archive_sha256),
                        Some(Sha256::digest(p.sigstore_bundle_json.as_bytes()).into()),
                        if self.archive_cache_dir.is_some() {
                            None
                        } else {
                            i64::try_from(p.archive_len()).ok()
                        },
                    ),
                    None => (TrustTier::Local, None, None, None),
                };
                state.bundles.insert(
                    id.id.clone(),
                    PlanStateRow {
                        bundle_id: id.id.clone(),
                        version: id.version.clone(),
                        publisher: id.publisher.clone(),
                        source_digest: item.cand.source_digest,
                        prepared_digest: item.cand.prepared_digest.clone(),
                        prepared_len: i64::try_from(item.cand.prepared_bytes.len()).unwrap_or(0),
                        archive_len,
                        trust_tier,
                        archive_sha256,
                        sigstore_sha256,
                        bundle: item.stripped.clone(),
                    },
                );
            }
            planned.push(PlannedItem {
                full_bundle: item.full_bundle,
                stripped: item.stripped,
                pre_extracted_native: item.pre_extracted_native,
                cand: item.cand,
                prov: item.prov,
                plan,
                needs_write,
            });
        }

        if let Err(e) =
            validate_install_catalog(state.bundles.values().map(|r| &r.bundle), None, &[], None)
        {
            return refuse(tx, e).await;
        }

        if write_count == 0 {
            tx.commit().await?;
            return Ok(vec![
                BundleInstallOutcome::Unchanged {
                    generation: initial_generation,
                };
                planned.len()
            ]);
        }

        let native_cache_dir = self.native_cache_dir.clone();
        let archive_cache_dir = self.archive_cache_dir.clone();
        let prepared_writes: Result<Vec<_>, BundleRegistryError> = tokio::task::spawn_blocking(
            move || {
                let policy_digest = OfficialPolicy::hya_official_bundles().digest();
                let _ = ensure_private_dir(&native_cache_dir);
                if let Some(dir) = archive_cache_dir.as_deref() {
                    let _ = ensure_private_dir(dir);
                }
                let prepare_one = |item: PlannedItem| -> Result<_, BundleRegistryError> {
                    if !item.needs_write {
                        return Ok((item.plan, false, None, None));
                    }
                    let native_meta = match item.pre_extracted_native {
                        Some((dir, meta))
                            if dir == native_cache_dir
                                && verify_extracted_native_fast(&native_cache_dir, &meta) =>
                        {
                            Some(Some(meta))
                        }
                        _ if crate::bundle::native_library_identity(&item.stripped).is_none() => {
                            Some(None)
                        }
                        _ => {
                            let extracted = if let Some(full) = item.full_bundle.as_ref() {
                                extract_native_library(&native_cache_dir, full)
                            } else {
                                PreparedCatalog::decode(
                                    &item.cand.prepared_bytes,
                                    &item.cand.prepared_digest,
                                )
                                .map_err(|e| e.to_string())
                                .and_then(|prep| {
                                    extract_native_library(&native_cache_dir, &prep.bundles()[0])
                                })
                            };
                            match extracted {
                                Ok(meta) => Some(meta),
                                Err(err) => {
                                    tracing::warn!(
                                        bundle_id = %item.stripped.identity().id,
                                        error = %err,
                                        "failed to pre-extract native library at install; will retry on load"
                                    );
                                    None
                                }
                            }
                        }
                    };
                    let (
                        archive_sha256,
                        sigstore_bundle_json,
                        signed_archive,
                        trust_tier,
                        root_digest,
                    ) = match item.prov {
                        Some(p) => {
                            let sha = p.archive_sha256;
                            let sig = p.sigstore_bundle_json.clone();
                            let tier = p.trust_tier;
                            let root = p.root_digest;
                            let inline = p
                                .into_archive_for_storage(archive_cache_dir.as_deref())
                                .map_err(data_err)?;
                            (Some(sha), Some(sig), inline, tier, Some(root))
                        }
                        None => (None, None, None, TrustTier::Local, None),
                    };
                    let id = item.stripped.identity();
                    let record = BundleRegistryRecord {
                        bundle_id: id.id.clone(),
                        version: id.version.clone(),
                        publisher: id.publisher.clone(),
                        source_digest: item.cand.source_digest,
                        prepared_digest: item.cand.prepared_digest,
                        prepared_bytes: item.cand.prepared_bytes,
                        installed_at: item.cand.installed_at,
                        trust_tier,
                        archive_sha256,
                        sigstore_bundle_json,
                        signed_archive,
                    };
                    let cache_entry = native_meta.and_then(|native| {
                        build_fast_cache_entry_for_record(
                            &record,
                            &item.stripped,
                            Some(&item.stripped),
                            trust_tier,
                            policy_digest,
                            root_digest,
                            native,
                        )
                    });
                    Ok((item.plan, true, Some(record), cache_entry))
                };
                let workers = write_count.min(parallel_verify_workers());
                if workers <= 1 {
                    return planned.into_iter().map(prepare_one).collect();
                }
                let inputs: Vec<std::sync::Mutex<Option<PlannedItem>>> = planned
                    .into_iter()
                    .map(|it| std::sync::Mutex::new(Some(it)))
                    .collect();
                let outputs: Vec<std::sync::Mutex<Option<Result<_, BundleRegistryError>>>> = (0
                    ..inputs.len())
                    .map(|_| std::sync::Mutex::new(None))
                    .collect();
                let next = AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let next = &next;
                        let inputs = &inputs;
                        let outputs = &outputs;
                        let prepare_one = &prepare_one;
                        scope.spawn(move || {
                            loop {
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                let Some(slot) = inputs.get(idx) else {
                                    break;
                                };
                                let Some(item) = slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take()
                                else {
                                    continue;
                                };
                                *outputs[idx]
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(prepare_one(item));
                            }
                        });
                    }
                });
                outputs
                    .into_iter()
                    .filter_map(|cell| {
                        cell.into_inner()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    })
                    .collect()
            },
        )
        .await
        .map_err(|e| data_err(format!("bundle install disk worker failed: {e}")))?;
        let prepared_writes = match prepared_writes {
            Ok(writes) => writes,
            Err(e) => return refuse(tx, e).await,
        };

        let mut actions = Vec::with_capacity(prepared_writes.len());
        for (plan, needs_write, record, cache_entry) in prepared_writes {
            if needs_write {
                for loser in &plan.displaced {
                    delete_bundle_rows(&mut tx, loser).await?;
                }
                if let Some(rec) = record {
                    write_registry_record(&mut tx, rec).await?;
                }
                if let Some(entry) = cache_entry {
                    write_fast_cache_entry(&mut tx, &entry).await?;
                }
            }
            actions.push((plan.action, needs_write));
        }

        let generation = advance_generation(&mut tx, initial_generation).await?;
        tx.commit().await?;
        checkpoint_wal_truncate(&self.pool).await;
        Ok(actions
            .into_iter()
            .map(|(action, needs_write)| {
                if !needs_write {
                    BundleInstallOutcome::Unchanged { generation }
                } else if action == BundleInstallAction::Install {
                    BundleInstallOutcome::Installed { generation }
                } else {
                    BundleInstallOutcome::Replaced { generation }
                }
            })
            .collect())
    }

    pub(crate) async fn stage_native_for_abi(
        &self,
        exp_gen: u64,
        resv: &[&str],
        reps: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
    ) -> Result<StagedNativeAbi, BundleRegistryError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let snap = Self::snapshot_from_transaction(&mut tx).await?;
        if snap.generation != exp_gen {
            return refuse(
                tx,
                data_err("installed bundles changed during update; retry hya update"),
            )
            .await;
        }
        let mut cat: BTreeMap<_, _> = snap
            .bundles
            .iter()
            .map(|l| (l.record.bundle_id.clone(), l.prepared.bundles()[0].clone()))
            .collect();
        let mut recs: BTreeMap<_, _> = snap
            .bundles
            .into_iter()
            .map(|l| (l.record.bundle_id.clone(), l.record))
            .collect();
        let (mut staged, mut previous) = (Vec::new(), Vec::new());
        for (cand, prov) in reps {
            validate_provenance(&cand, prov.as_ref())?;
            let inc = decode_candidate(resv, &cand)?;
            let id = inc.identity();
            let valid = is_native(&inc)
                && cat.get(&id.id).is_some_and(|old| {
                    is_native(old)
                        && old.identity().publisher == id.publisher
                        && !is_downgrade(&id.version, &old.identity().version)
                });
            let Some(rec) = recs.remove(&id.id).filter(|r| {
                valid
                    && (r.trust_tier != TrustTier::Official
                        || prov
                            .as_ref()
                            .is_some_and(|p| p.trust_tier() == TrustTier::Official))
            }) else {
                return refuse(
                    tx,
                    data_err(format!("invalid native ABI replacement for {}", id.id)),
                )
                .await;
            };
            previous.push(rec);
            cat.insert(id.id.clone(), inc.clone());
            staged.push((inc, cand, prov));
        }
        validate_install_catalog(cat.values(), None, &[], None)?;
        let policy_digest = OfficialPolicy::hya_official_bundles().digest();
        for (inc, cand, prov) in staged {
            let native = extract_native_library(&self.native_cache_dir, &inc).ok();
            let (archive_sha256, sigstore_bundle_json, signed_archive, trust_tier, root_digest) =
                match prov {
                    Some(p) => {
                        let sha = p.archive_sha256;
                        let sig = p.sigstore_bundle_json.clone();
                        let tier = p.trust_tier;
                        let root = p.root_digest;
                        let inline =
                            match p.into_archive_for_storage(self.archive_cache_dir.as_deref()) {
                                Ok(inline) => inline,
                                Err(e) => return refuse(tx, data_err(e)).await,
                            };
                        (Some(sha), Some(sig), inline, tier, Some(root))
                    }
                    None => (None, None, None, TrustTier::Local, None),
                };
            let id = inc.identity();
            let record = BundleRegistryRecord {
                bundle_id: id.id.clone(),
                version: id.version.clone(),
                publisher: id.publisher.clone(),
                source_digest: cand.source_digest,
                prepared_digest: cand.prepared_digest,
                prepared_bytes: cand.prepared_bytes,
                installed_at: cand.installed_at,
                trust_tier,
                archive_sha256,
                sigstore_bundle_json,
                signed_archive,
            };
            let cache_entry = native.and_then(|meta| {
                build_fast_cache_entry_for_record(
                    &record,
                    &inc,
                    None,
                    trust_tier,
                    policy_digest,
                    root_digest,
                    meta,
                )
            });
            write_registry_record(&mut tx, record).await?;
            if let Some(entry) = cache_entry {
                write_fast_cache_entry(&mut tx, &entry).await?;
            }
        }
        let generation = advance_generation(&mut tx, snap.generation).await?;
        Ok(StagedNativeAbi {
            pool: self.pool.clone(),
            transaction: tx,
            rollback: NativeAbiRollback {
                generation,
                previous,
            },
        })
    }

    pub async fn plan_install(
        &self,
        resv: &[&str],
        pol: NamespaceInstallPolicy,
        cand: &BundleInstallCandidate,
    ) -> Result<BundleInstallPlan, BundleRegistryError> {
        let mut plans = self
            .plan_install_batch(resv, pol, std::slice::from_ref(cand))
            .await?;
        plans
            .pop()
            .ok_or_else(|| data_err("plan install batch returned no plan"))
    }

    pub async fn uninstall(&self, id: &str) -> Result<BundleUninstallOutcome, BundleRegistryError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let state = match Self::load_plan_state_in_tx(&mut tx).await {
            Ok(s) => s,
            Err(e) => return refuse(tx, e).await,
        };
        if !state.bundles.contains_key(id) && !state.unreadable.contains_key(id) {
            return refuse(
                tx,
                BundleRegistryError::BundleNotFound {
                    bundle_id: id.into(),
                },
            )
            .await;
        }
        let rem: Vec<_> = state
            .bundles
            .values()
            .filter(|r| r.bundle_id != id)
            .map(|r| r.bundle.clone())
            .collect();
        if !rem.is_empty()
            && let Err(e) = BundleCatalog::from_prepared(&rem)
        {
            return refuse(tx, e.into()).await;
        }
        let removed_archive_sha = state.bundles.get(id).and_then(|r| r.archive_sha256);
        let still_referenced = removed_archive_sha.is_some_and(|sha| {
            !state.unreadable.is_empty()
                || state
                    .bundles
                    .values()
                    .any(|r| r.bundle_id != id && r.archive_sha256 == Some(sha))
        });
        if delete_bundle_rows(&mut tx, id).await? != 1 {
            return Err(data_err("bundle registry uninstall row is missing"));
        }
        let generation = advance_generation(&mut tx, state.generation).await?;
        tx.commit().await?;
        checkpoint_wal_truncate(&self.pool).await;
        if let (Some(dir), Some(sha)) = (self.archive_cache_dir.as_deref(), removed_archive_sha)
            && !still_referenced
        {
            let _ = std::fs::remove_file(archive_path_in(dir, &sha));
        }
        Ok(BundleUninstallOutcome::Removed { generation })
    }

    pub async fn verified_catalogs(
        &self,
    ) -> Result<
        (
            u64,
            Vec<PreparedCatalog>,
            Vec<UnreadableBundleRegistryRecord>,
        ),
        BundleRegistryError,
    > {
        let mut tx = self.pool.begin().await?;
        let generation = Self::generation_in(&mut tx).await?;
        let policy = OfficialPolicy::hya_official_bundles();
        let policy_digest = policy.digest();
        let current_root_digest = bundle_trusted_root_digest().ok();
        let rows = sqlx::query(FAST_CATALOG_ROWS).fetch_all(&mut *tx).await?;

        enum SlotResult {
            Catalog(PreparedCatalog),
            Missed(String),
        }

        let mut slots = Vec::with_capacity(rows.len());
        let mut missed_ids = Vec::new();
        for row in rows {
            let bundle_id: String = row.try_get("bundle_id")?;
            if let Some(catalog) = try_decode_fast_catalog_row(
                &row,
                &bundle_id,
                &self.native_cache_dir,
                self.archive_cache_dir.as_deref(),
                &policy_digest,
                current_root_digest.as_ref(),
            )? {
                slots.push(SlotResult::Catalog(catalog));
            } else {
                missed_ids.push(bundle_id.clone());
                slots.push(SlotResult::Missed(bundle_id));
            }
        }

        let mut missed_records = Vec::with_capacity(missed_ids.len());
        for bundle_id in &missed_ids {
            if let Some(row) = sqlx::query(INSTALLED_ROW_BY_ID)
                .bind(bundle_id)
                .fetch_optional(&mut *tx)
                .await?
            {
                missed_records.push(record_from_row(&row)?);
            }
        }
        tx.commit().await?;

        if missed_records.is_empty() {
            let catalogs = slots
                .into_iter()
                .filter_map(|slot| match slot {
                    SlotResult::Catalog(catalog) => Some(catalog),
                    SlotResult::Missed(_) => None,
                })
                .collect();
            return Ok((generation, catalogs, Vec::new()));
        }

        let verified = verify_records_parallel(
            missed_records,
            self.native_cache_dir.clone(),
            self.archive_cache_dir.clone(),
            policy,
        )
        .await?;

        let mut backfill = Vec::new();
        let mut verified_by_id: BTreeMap<
            String,
            Result<PreparedCatalog, UnreadableBundleRegistryRecord>,
        > = BTreeMap::new();
        for item in verified {
            match item {
                VerifiedRowOutcome::Readable {
                    bundle_id,
                    catalog,
                    cache_entry,
                    ..
                } => {
                    if let Some(entry) = cache_entry {
                        backfill.push(*entry);
                    }
                    verified_by_id.insert(bundle_id, Ok(catalog));
                }
                VerifiedRowOutcome::Unreadable(unreadable) => {
                    verified_by_id.insert(unreadable.bundle_id.clone(), Err(unreadable));
                }
            }
        }

        if !backfill.is_empty() {
            self.persist_fast_cache_entries_best_effort(&backfill).await;
        }

        let mut catalogs = Vec::with_capacity(slots.len());
        let mut unreadable = Vec::new();
        for slot in slots {
            match slot {
                SlotResult::Catalog(catalog) => catalogs.push(catalog),
                SlotResult::Missed(bundle_id) => {
                    if let Some(outcome) = verified_by_id.remove(&bundle_id) {
                        match outcome {
                            Ok(catalog) => catalogs.push(catalog),
                            Err(row) => unreadable.push(row),
                        }
                    }
                }
            }
        }

        Ok((generation, catalogs, unreadable))
    }

    pub(crate) async fn verified_cli_entries(
        &self,
    ) -> Result<Vec<BundleCliCacheEntry>, BundleRegistryError> {
        let mut tx = self.pool.begin().await?;
        let policy = OfficialPolicy::hya_official_bundles();
        let policy_digest = policy.digest();
        let current_root_digest = bundle_trusted_root_digest().ok();
        let rows = sqlx::query(FAST_CLI_ROWS).fetch_all(&mut *tx).await?;

        enum CliSlot {
            Hit(BundleCliCacheEntry),
            Missed(String),
        }

        let mut slots = Vec::with_capacity(rows.len());
        let mut missed_ids = Vec::new();
        for row in rows {
            let bundle_id: String = row.try_get("bundle_id")?;
            if let Some(entry) = try_decode_fast_cli_row(
                &row,
                &bundle_id,
                self.archive_cache_dir.as_deref(),
                &policy_digest,
                current_root_digest.as_ref(),
            )? {
                slots.push(CliSlot::Hit(entry));
            } else {
                missed_ids.push(bundle_id.clone());
                slots.push(CliSlot::Missed(bundle_id));
            }
        }

        let mut missed_records = Vec::with_capacity(missed_ids.len());
        for bundle_id in &missed_ids {
            if let Some(row) = sqlx::query(INSTALLED_ROW_BY_ID)
                .bind(bundle_id)
                .fetch_optional(&mut *tx)
                .await?
            {
                missed_records.push(record_from_row(&row)?);
            }
        }
        tx.commit().await?;

        if missed_records.is_empty() {
            let entries = slots
                .into_iter()
                .filter_map(|slot| match slot {
                    CliSlot::Hit(entry) => Some(entry),
                    CliSlot::Missed(_) => None,
                })
                .collect();
            return Ok(entries);
        }

        let verified = verify_records_parallel(
            missed_records,
            self.native_cache_dir.clone(),
            self.archive_cache_dir.clone(),
            policy,
        )
        .await?;
        let mut backfill = Vec::new();
        let mut by_id = BTreeMap::new();
        for item in verified {
            if let VerifiedRowOutcome::Readable {
                bundle_id,
                catalog,
                cache_entry,
                ..
            } = item
            {
                if let Some(entry) = cache_entry {
                    backfill.push(*entry);
                }
                let bundle = &catalog.bundles()[0];
                by_id.insert(
                    bundle_id,
                    BundleCliCacheEntry {
                        bundle_id: bundle.identity().id.clone(),
                        overrides: bundle.overrides().map(ToOwned::to_owned),
                        requires: bundle.requires().to_vec(),
                        cli: bundle.cli().to_vec(),
                    },
                );
            }
        }
        if !backfill.is_empty() {
            self.persist_fast_cache_entries_best_effort(&backfill).await;
        }

        let mut entries = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                CliSlot::Hit(entry) => entries.push(entry),
                CliSlot::Missed(bundle_id) => {
                    if let Some(entry) = by_id.remove(&bundle_id) {
                        entries.push(entry);
                    }
                }
            }
        }
        Ok(entries)
    }

    async fn persist_fast_cache_entries_best_effort(&self, entries: &[FastCacheEntry]) {
        let mut tx = match self.pool.begin_with("BEGIN IMMEDIATE").await {
            Ok(tx) => tx,
            Err(error) => {
                tracing::debug!(error = %error, "skipping bundle fast-cache backfill");
                return;
            }
        };
        for entry in entries {
            if let Err(error) = write_fast_cache_entry_guarded(&mut tx, entry).await {
                tracing::debug!(
                    bundle_id = %entry.bundle_id,
                    error = %error,
                    "skipping bundle fast-cache entry backfill"
                );
                let _ = tx.rollback().await;
                return;
            }
        }
        if let Err(error) = tx.commit().await {
            tracing::debug!(error = %error, "skipping bundle fast-cache backfill commit");
        } else {
            checkpoint_wal_truncate(&self.pool).await;
        }
    }

    async fn load_plan_state_in_tx(
        tx: &mut Transaction<'_, Sqlite>,
    ) -> Result<LightweightPlanState, BundleRegistryError> {
        let generation = Self::generation_in(tx).await?;
        let rows = sqlx::query(PLAN_STATE_ROWS).fetch_all(&mut **tx).await?;
        let mut bundles = BTreeMap::new();
        let mut unreadable = BTreeMap::new();
        let mut missed_ids = Vec::new();
        for row in rows {
            let bundle_id: String = row.try_get("bundle_id")?;
            if let Some(plan_row) = try_decode_plan_state_row(&row, &bundle_id)? {
                bundles.insert(bundle_id, plan_row);
            } else {
                missed_ids.push(bundle_id);
            }
        }
        for bundle_id in missed_ids {
            let Some(row) = sqlx::query(INSTALLED_ROW_NO_ARCHIVE_BY_ID)
                .bind(&bundle_id)
                .fetch_optional(&mut **tx)
                .await?
            else {
                continue;
            };
            let archive_len: Option<i64> = row.try_get("archive_len")?;
            let rec = record_from_row_without_archive(&row)?;
            match decode_record(&rec) {
                Ok(prepared) => {
                    let stripped =
                        crate::bundle::without_native_library_payload(&prepared.bundles()[0]);
                    let sigstore_sha256 = rec
                        .sigstore_bundle_json
                        .as_deref()
                        .map(|s| Sha256::digest(s.as_bytes()).into());
                    let prepared_len = i64::try_from(rec.prepared_bytes.len()).unwrap_or(0);
                    bundles.insert(
                        rec.bundle_id.clone(),
                        PlanStateRow {
                            bundle_id: rec.bundle_id,
                            version: rec.version,
                            publisher: rec.publisher,
                            source_digest: rec.source_digest,
                            prepared_digest: rec.prepared_digest,
                            prepared_len,
                            archive_len,
                            trust_tier: rec.trust_tier,
                            archive_sha256: rec.archive_sha256,
                            sigstore_sha256,
                            bundle: stripped,
                        },
                    );
                }
                Err(e) => {
                    let unread = unreadable_record_ref(&rec, &e);
                    unreadable.insert(unread.bundle_id.clone(), unread);
                }
            }
        }
        Ok(LightweightPlanState {
            generation,
            bundles,
            unreadable,
        })
    }

    async fn snapshot_from_transaction(
        tx: &mut Transaction<'_, Sqlite>,
    ) -> Result<LoadedBundleRegistrySnapshot, BundleRegistryError> {
        let (generation, rows) = (
            Self::generation_in(tx).await?,
            sqlx::query(INSTALLED_ROWS).fetch_all(&mut **tx).await?,
        );
        let (mut bundles, mut unreadable) = (Vec::with_capacity(rows.len()), Vec::new());
        for row in rows {
            let r = record_from_row(&row)?;
            match decode_record(&r) {
                Ok(prepared) => bundles.push(LoadedBundleRegistryRecord {
                    trust_tier: if r.trust_tier == TrustTier::Official {
                        TrustTier::Local
                    } else {
                        r.trust_tier
                    },
                    record: r,
                    prepared,
                }),
                Err(e) => unreadable.push(unreadable_record_ref(&r, &e)),
            }
        }
        Ok(LoadedBundleRegistrySnapshot {
            generation,
            bundles,
            unreadable,
        })
    }

    async fn generation_in(tx: &mut Transaction<'_, Sqlite>) -> Result<u64, BundleRegistryError> {
        decode_generation(
            sqlx::query_scalar(
                "SELECT generation FROM bundle_registry_generation WHERE singleton = 1",
            )
            .fetch_one(&mut **tx)
            .await?,
        )
    }

    async fn migrate(pool: &sqlx::SqlitePool) -> Result<(), BundleRegistryError> {
        if sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(pool)
            .await?
            == SCHEMA_VERSION
        {
            return Ok(());
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        if sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?
            != SCHEMA_VERSION
        {
            crate::store::embedded_migrator(BUNDLE_MIGRATIONS)
                .await?
                .run_direct(&mut *tx)
                .await?;
            sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn data_err(m: impl Into<String>) -> BundleRegistryError {
    BundleRegistryError::BundleRegistryData(m.into())
}

async fn checkpoint_wal_truncate(pool: &sqlx::SqlitePool) {
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await;
}

fn bundle_sigstore_cache_dir() -> Option<PathBuf> {
    crate::store::user_cache_dir().map(|p| p.join("sigstore"))
}

pub(crate) fn cached_bundle_verifier()
-> Result<(Arc<BundleVerifier>, [u8; 32]), crate::bundle_trust::TrustError> {
    crate::bundle_trust::cached_bundle_verifier(bundle_sigstore_cache_dir().as_deref())
}

fn bundle_trusted_root_digest() -> Result<[u8; 32], crate::bundle_trust::TrustError> {
    crate::bundle_trust::trusted_root_digest(bundle_sigstore_cache_dir().as_deref())
}

fn parallel_verify_workers() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, 8)
}

pub(crate) fn is_downgrade(inc: &str, inst: &str) -> bool {
    matches!((semver::Version::parse(inc), semver::Version::parse(inst)), (Ok(a), Ok(b)) if a < b)
}

pub(crate) fn native_abi_major(b: &Bundle) -> Option<u32> {
    b.runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
        .and_then(|rt| rt.abi_version)
}

pub(crate) fn check_reserved_agents(
    inc: &Bundle,
    resv: &[&str],
) -> Result<(), BundleRegistryError> {
    if let Some(a) = inc.agents().iter().find(|a| resv.contains(&a.id.as_str())) {
        return Err(BundleRegistryError::BundleAgentIdReserved {
            bundle_id: inc.identity().id.clone(),
            agent_id: a.id.as_str().into(),
        });
    }
    Ok(())
}

pub(crate) fn validate_install_catalog<'a>(
    inst: impl Iterator<Item = &'a Bundle>,
    rep: Option<&str>,
    disp: &[String],
    inc: Option<&'a Bundle>,
) -> Result<(), BundleRegistryError> {
    BundleCatalog::from_prepared(
        &inst
            .filter(|b| rep != Some(b.identity().id.as_str()) && !disp.contains(&b.identity().id))
            .chain(inc)
            .cloned()
            .collect::<Vec<_>>(),
    )?;
    Ok(())
}

fn plan_install_step<'a, D: PartialEq + ?Sized + 'a>(
    inst: impl Iterator<Item = (&'a Bundle, &'a D)> + Clone,
    inc: &Bundle,
    dig: &D,
    pol: NamespaceInstallPolicy,
    scope: InstallScope,
) -> Result<(BundleInstallPlan, bool, bool), BundleRegistryError> {
    let (idr, bid, ver) = (inc.identity(), &inc.identity().id, &inc.identity().version);
    if let Some(m) = native_abi_major(inc) {
        crate::bundle::require_native_abi(bid, Some(m))?;
    }
    let ex = inst.clone().find(|(b, _)| &b.identity().id == bid);
    let (iv, same, deny) = (
        ex.map(|(b, _)| &b.identity().version),
        ex.is_some_and(|(_, d)| d == dig),
        pol != NamespaceInstallPolicy::OverwriteConflicts,
    );
    let abi_up = pol == NamespaceInstallPolicy::UpgradeNativeAbi
        && scope == InstallScope::User
        && ex.is_some_and(|(o, _)| {
            o.identity().publisher == idr.publisher
                && matches!(
                    (native_abi_major(o), native_abi_major(inc)),
                    (Some(1 | 2), Some(3))
                )
        });
    if let Some(old) = iv
        && !same
        && deny
        && is_downgrade(ver, old)
    {
        return Err(BundleRegistryError::BundleDowngradeRequired {
            bundle_id: bid.clone(),
            installed_version: old.clone(),
            incoming_version: ver.clone(),
        });
    }
    let displaced: Vec<String> = inst
        .map(|(b, _)| b)
        .filter(|b| &b.identity().id != bid && b.namespace() == inc.namespace())
        .map(|b| b.identity().id.clone())
        .collect();
    if let Some(owner) = displaced.first()
        && deny
    {
        return Err(BundleRegistryError::NamespaceConflict {
            namespace: inc.namespace().into(),
            existing_bundle_id: owner.clone(),
            incoming_bundle_id: bid.clone(),
        });
    }
    let rep = !same && iv.is_some_and(|old| old != ver || abi_up);
    let action = match iv {
        None => BundleInstallAction::Install,
        Some(_) if same => BundleInstallAction::Unchanged,
        Some(old) if old == ver && !abi_up && (deny || scope == InstallScope::User) => {
            return Err(BundleRegistryError::BundleContentConflict {
                bundle_id: bid.clone(),
                version: ver.clone(),
            });
        }
        Some(old) => BundleInstallAction::Replace {
            installed_version: old.clone(),
        },
    };
    Ok((BundleInstallPlan { action, displaced }, rep, ex.is_none()))
}

pub(crate) fn plan_install<'a, D: PartialEq + ?Sized + 'a>(
    inst: impl Iterator<Item = (&'a Bundle, &'a D)> + Clone,
    inc: &Bundle,
    dig: &D,
    pol: NamespaceInstallPolicy,
    scope: InstallScope,
) -> Result<BundleInstallPlan, BundleRegistryError> {
    let (plan, rep, ex_is_none) = plan_install_step(inst.clone(), inc, dig, pol, scope)?;
    if scope == InstallScope::User {
        let bid = &inc.identity().id;
        validate_install_catalog(
            inst.map(|(b, _)| b),
            rep.then_some(bid.as_str()),
            &plan.displaced,
            (ex_is_none || rep || !plan.displaced.is_empty()).then_some(inc),
        )?;
    }
    Ok(plan)
}

fn plan_registry_step(
    state: &mut LightweightPlanState,
    pol: NamespaceInstallPolicy,
    inc: &Bundle,
    dig: &[u8; 32],
) -> Result<BundleInstallPlan, BundleRegistryError> {
    let (mut plan, _, _) = plan_install_step(
        state
            .bundles
            .values()
            .map(|r| (&r.bundle, &r.source_digest)),
        inc,
        dig,
        pol,
        InstallScope::User,
    )?;
    if plan.action == BundleInstallAction::Install
        && let Some(row) = state.unreadable.remove(&inc.identity().id)
    {
        plan.action = BundleInstallAction::Replace {
            installed_version: row.version,
        };
    }
    Ok(plan)
}

fn provenance_already_recorded(
    existing: &PlanStateRow,
    cand: &BundleInstallCandidate,
    prov: &BundleInstallProvenance,
    archive_cache_dir: Option<&Path>,
) -> bool {
    let expected_sig_sha: [u8; 32] = Sha256::digest(prov.sigstore_bundle_json.as_bytes()).into();
    let expected_prepared_len = i64::try_from(cand.prepared_bytes.len()).ok();
    if existing.trust_tier != prov.trust_tier
        || existing.archive_sha256 != Some(prov.archive_sha256)
        || existing.sigstore_sha256 != Some(expected_sig_sha)
        || existing.prepared_digest != cand.prepared_digest
        || Some(existing.prepared_len) != expected_prepared_len
    {
        return false;
    }
    match existing.archive_len {
        Some(inline_len) => i64::try_from(prov.archive_len()).ok() == Some(inline_len),
        None => archive_cache_dir.is_some_and(|dir| {
            verify_external_archive_len(dir, &prov.archive_sha256, prov.archive_len())
        }),
    }
}

fn record_from_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<BundleRegistryRecord, BundleRegistryError> {
    let mut rec = record_from_row_without_archive(row)?;
    rec.signed_archive = row.try_get("signed_archive")?;
    Ok(rec)
}

fn record_from_row_without_archive(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<BundleRegistryRecord, BundleRegistryError> {
    let bundle_id: String = row.try_get("bundle_id")?;
    let source_digest: [u8; 32] = row
        .try_get::<Vec<u8>, _>("source_digest")?
        .try_into()
        .map_err(|d: Vec<u8>| {
            data_err(format!(
                "bundle `{bundle_id}` source digest has {} bytes, expected 32",
                d.len()
            ))
        })?;
    let trust_tier = match row.try_get::<&str, _>("trust_tier")? {
        "official" => TrustTier::Official,
        "verified" => TrustTier::Verified,
        _ => TrustTier::Local,
    };
    Ok(BundleRegistryRecord {
        trust_tier,
        archive_sha256: row
            .try_get::<Option<Vec<u8>>, _>("archive_sha256")?
            .and_then(|b| b.try_into().ok()),
        sigstore_bundle_json: row.try_get("sigstore_bundle_json")?,
        signed_archive: None,
        version: row.try_get("version")?,
        publisher: row.try_get("publisher")?,
        prepared_digest: row.try_get("prepared_digest")?,
        prepared_bytes: row.try_get("prepared_bytes")?,
        installed_at: row.try_get("installed_at")?,
        bundle_id,
        source_digest,
    })
}

fn snapshot_cache_matches(
    row: &sqlx::sqlite::SqliteRow,
    record: &BundleRegistryRecord,
) -> Result<bool, BundleRegistryError> {
    let Some(cache_format_version) = row.try_get::<Option<i64>, _>("cache_format_version")? else {
        return Ok(false);
    };
    if cache_format_version != i64::from(crate::bundle::validation::PREPARED_FORMAT_VERSION) {
        return Ok(false);
    }
    let prepared_len: i64 = row.try_get("prepared_len")?;
    let cache_version: Option<String> = row.try_get("cache_version")?;
    let cache_publisher: Option<String> = row.try_get("cache_publisher")?;
    let cache_source_digest: Option<Vec<u8>> = row.try_get("cache_source_digest")?;
    let cache_prepared_digest: Option<String> = row.try_get("cache_prepared_digest")?;
    let cache_prepared_len: Option<i64> = row.try_get("cache_prepared_len")?;
    Ok(cache_version.as_deref() == Some(record.version.as_str())
        && cache_publisher.as_deref() == Some(record.publisher.as_str())
        && cache_source_digest.as_deref() == Some(record.source_digest.as_slice())
        && cache_prepared_digest.as_deref() == Some(record.prepared_digest.as_str())
        && cache_prepared_len == Some(prepared_len))
}

fn try_decode_plan_state_row(
    row: &sqlx::sqlite::SqliteRow,
    bundle_id: &str,
) -> Result<Option<PlanStateRow>, BundleRegistryError> {
    let Some(cache_format_version) = row.try_get::<Option<i64>, _>("cache_format_version")? else {
        return Ok(None);
    };
    if cache_format_version != i64::from(crate::bundle::validation::PREPARED_FORMAT_VERSION) {
        return Ok(None);
    }
    let version: String = row.try_get("version")?;
    let publisher: String = row.try_get("publisher")?;
    let source_digest_vec: Vec<u8> = row.try_get("source_digest")?;
    let prepared_digest: String = row.try_get("prepared_digest")?;
    let prepared_len: i64 = row.try_get("prepared_len")?;
    let archive_len: Option<i64> = row.try_get("archive_len")?;

    let cache_version: Option<String> = row.try_get("cache_version")?;
    let cache_publisher: Option<String> = row.try_get("cache_publisher")?;
    let cache_source_digest: Option<Vec<u8>> = row.try_get("cache_source_digest")?;
    let cache_prepared_digest: Option<String> = row.try_get("cache_prepared_digest")?;
    let cache_prepared_len: Option<i64> = row.try_get("cache_prepared_len")?;
    let cache_archive_len: Option<i64> = row.try_get("cache_archive_len")?;
    if cache_version.as_deref() != Some(version.as_str())
        || cache_publisher.as_deref() != Some(publisher.as_str())
        || cache_source_digest.as_deref() != Some(source_digest_vec.as_slice())
        || cache_prepared_digest.as_deref() != Some(prepared_digest.as_str())
        || cache_prepared_len != Some(prepared_len)
        || cache_archive_len != archive_len
    {
        return Ok(None);
    }
    let Ok(source_digest) = <[u8; 32]>::try_from(source_digest_vec) else {
        return Ok(None);
    };
    let Some(claimed_label) = row.try_get::<Option<String>, _>("cache_claimed_trust_tier")? else {
        return Ok(None);
    };
    let Some(trust_tier) = parse_trust_tier_label(&claimed_label) else {
        return Ok(None);
    };
    let Some(manifest_bytes) = row.try_get::<Option<Vec<u8>>, _>("cache_manifest_bytes")? else {
        return Ok(None);
    };
    let Ok(bundle) = serde_json::from_slice::<Bundle>(&manifest_bytes) else {
        return Ok(None);
    };
    let id = bundle.identity();
    if id.id != bundle_id || id.version != version || id.publisher != publisher {
        return Ok(None);
    }
    let archive_sha256 = row
        .try_get::<Option<Vec<u8>>, _>("cache_archive_sha256")?
        .and_then(|b| <[u8; 32]>::try_from(b).ok());
    let sigstore_sha256 = row
        .try_get::<Option<Vec<u8>>, _>("cache_sigstore_sha256")?
        .and_then(|b| <[u8; 32]>::try_from(b).ok());
    Ok(Some(PlanStateRow {
        bundle_id: bundle_id.to_owned(),
        version,
        publisher,
        source_digest,
        prepared_digest,
        prepared_len,
        archive_len,
        trust_tier,
        archive_sha256,
        sigstore_sha256,
        bundle,
    }))
}

fn validate_fast_cache_common(
    row: &sqlx::sqlite::SqliteRow,
    archive_cache_dir: Option<&Path>,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<TrustTier>, BundleRegistryError> {
    let Some(cache_format_version) = row.try_get::<Option<i64>, _>("cache_format_version")? else {
        return Ok(None);
    };
    if cache_format_version != i64::from(crate::bundle::validation::PREPARED_FORMAT_VERSION) {
        return Ok(None);
    }

    let version: String = row.try_get("version")?;
    let publisher: String = row.try_get("publisher")?;
    let source_digest: Vec<u8> = row.try_get("source_digest")?;
    let prepared_digest: String = row.try_get("prepared_digest")?;
    let prepared_len: i64 = row.try_get("prepared_len")?;
    let archive_len: Option<i64> = row.try_get("archive_len")?;

    let cache_version: Option<String> = row.try_get("cache_version")?;
    let cache_publisher: Option<String> = row.try_get("cache_publisher")?;
    let cache_source_digest: Option<Vec<u8>> = row.try_get("cache_source_digest")?;
    let cache_prepared_digest: Option<String> = row.try_get("cache_prepared_digest")?;
    let cache_prepared_len: Option<i64> = row.try_get("cache_prepared_len")?;
    let cache_archive_len: Option<i64> = row.try_get("cache_archive_len")?;

    if cache_version.as_deref() != Some(version.as_str())
        || cache_publisher.as_deref() != Some(publisher.as_str())
        || cache_source_digest.as_deref() != Some(source_digest.as_slice())
        || cache_prepared_digest.as_deref() != Some(prepared_digest.as_str())
        || cache_prepared_len != Some(prepared_len)
        || cache_archive_len != archive_len
    {
        return Ok(None);
    }

    let Some(claimed_label) = row.try_get::<Option<String>, _>("cache_claimed_trust_tier")? else {
        return Ok(None);
    };
    let Some(verified_label) = row.try_get::<Option<String>, _>("cache_verified_trust_tier")?
    else {
        return Ok(None);
    };
    let (Some(claimed_tier), Some(verified_tier)) = (
        parse_trust_tier_label(&claimed_label),
        parse_trust_tier_label(&verified_label),
    ) else {
        return Ok(None);
    };

    if claimed_tier == TrustTier::Official {
        let Some(root_digest) = current_root_digest else {
            return Ok(None);
        };
        let cache_policy: Option<Vec<u8>> = row.try_get("cache_policy_digest")?;
        let cache_root: Option<Vec<u8>> = row.try_get("cache_root_digest")?;
        if cache_policy.as_deref() != Some(policy_digest.as_slice())
            || cache_root.as_deref() != Some(root_digest.as_slice())
        {
            return Ok(None);
        }
        if verified_tier == TrustTier::Official && archive_len.is_none() {
            let Some(sha_vec) = row.try_get::<Option<Vec<u8>>, _>("cache_archive_sha256")? else {
                return Ok(None);
            };
            let Ok(sha) = <[u8; 32]>::try_from(sha_vec) else {
                return Ok(None);
            };
            let Some(dir) = archive_cache_dir else {
                return Ok(None);
            };
            if !verify_external_archive_stat(dir, &sha) {
                return Ok(None);
            }
        }
    }

    Ok(Some(verified_tier))
}

fn try_decode_fast_catalog_row(
    row: &sqlx::sqlite::SqliteRow,
    bundle_id: &str,
    native_cache_dir: &Path,
    archive_cache_dir: Option<&Path>,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<PreparedCatalog>, BundleRegistryError> {
    let Some(verified_tier) =
        validate_fast_cache_common(row, archive_cache_dir, policy_digest, current_root_digest)?
    else {
        return Ok(None);
    };
    let Some(manifest_bytes) = row.try_get::<Option<Vec<u8>>, _>("cache_manifest_bytes")? else {
        return Ok(None);
    };
    let native_sha256: Option<String> = row.try_get("cache_native_sha256")?;
    if let Some(sha256) = native_sha256 {
        let (Some(size), Some(mtime_secs), Some(mtime_nanos), Some(ino)) = (
            row.try_get::<Option<i64>, _>("cache_native_size")?,
            row.try_get::<Option<i64>, _>("cache_native_mtime_secs")?,
            row.try_get::<Option<i64>, _>("cache_native_mtime_nanos")?,
            row.try_get::<Option<i64>, _>("cache_native_ino")?,
        ) else {
            return Ok(None);
        };
        let meta = ExtractedNativeMeta {
            sha256,
            size,
            mtime_secs,
            mtime_nanos,
            ino,
        };
        if !verify_extracted_native_fast(native_cache_dir, &meta) {
            return Ok(None);
        }
    }

    let Ok(bundle) = serde_json::from_slice::<Bundle>(&manifest_bytes) else {
        return Ok(None);
    };
    if bundle.identity().id != bundle_id {
        return Ok(None);
    }
    let prepared_digest: String = row.try_get("prepared_digest")?;
    let Ok(catalog) =
        PreparedCatalog::from_verified_manifest_bundle(bundle, prepared_digest, verified_tier)
    else {
        return Ok(None);
    };
    Ok(Some(catalog))
}

fn try_decode_fast_summary_row(
    row: &sqlx::sqlite::SqliteRow,
    bundle_id: &str,
    archive_cache_dir: Option<&Path>,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<InstalledBundleSummary>, BundleRegistryError> {
    let Some(verified_tier) =
        validate_fast_cache_common(row, archive_cache_dir, policy_digest, current_root_digest)?
    else {
        return Ok(None);
    };
    let Some(manifest_bytes) = row.try_get::<Option<Vec<u8>>, _>("cache_manifest_bytes")? else {
        return Ok(None);
    };
    let version: String = row.try_get("version")?;
    let publisher: String = row.try_get("publisher")?;
    let source_digest_vec: Vec<u8> = row.try_get("source_digest")?;
    let Ok(source_digest) = <[u8; 32]>::try_from(source_digest_vec) else {
        return Ok(None);
    };
    let prepared_digest: String = row.try_get("prepared_digest")?;
    let Ok(bundle) = serde_json::from_slice::<Bundle>(&manifest_bytes) else {
        return Ok(None);
    };
    let id = bundle.identity();
    if id.id != bundle_id || id.version != version || id.publisher != publisher {
        return Ok(None);
    }
    let archive_sha256 = row
        .try_get::<Option<Vec<u8>>, _>("cache_archive_sha256")?
        .and_then(|b| <[u8; 32]>::try_from(b).ok());
    let abi = native_abi_major(&bundle);
    Ok(Some(InstalledBundleSummary {
        bundle_id: bundle_id.to_owned(),
        version,
        publisher,
        source_digest,
        prepared_digest,
        trust_tier: verified_tier,
        archive_sha256,
        native_abi_major: abi,
        bundle,
    }))
}

fn try_decode_fast_cli_row(
    row: &sqlx::sqlite::SqliteRow,
    bundle_id: &str,
    archive_cache_dir: Option<&Path>,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<BundleCliCacheEntry>, BundleRegistryError> {
    if validate_fast_cache_common(row, archive_cache_dir, policy_digest, current_root_digest)?
        .is_none()
    {
        return Ok(None);
    }
    let Some(cli_json) = row.try_get::<Option<Vec<u8>>, _>("cache_cli_json")? else {
        return Ok(None);
    };
    let Some(requires_json) = row.try_get::<Option<Vec<u8>>, _>("cache_requires_json")? else {
        return Ok(None);
    };
    let overrides: Option<String> = row.try_get("cache_overrides")?;
    let Ok(cli) = serde_json::from_slice::<Vec<CliCommand>>(&cli_json) else {
        return Ok(None);
    };
    let Ok(requires) = serde_json::from_slice::<Vec<String>>(&requires_json) else {
        return Ok(None);
    };
    Ok(Some(BundleCliCacheEntry {
        bundle_id: bundle_id.to_owned(),
        overrides,
        requires,
        cli,
    }))
}

async fn verify_records_parallel(
    records: Vec<BundleRegistryRecord>,
    native_cache_dir: PathBuf,
    archive_cache_dir: Option<PathBuf>,
    policy: OfficialPolicy,
) -> Result<Vec<VerifiedRowOutcome>, BundleRegistryError> {
    tokio::task::spawn_blocking(move || {
        let needs_root = records
            .iter()
            .any(|record| record.trust_tier == TrustTier::Official);
        let root_bundle = if needs_root {
            cached_bundle_verifier().ok()
        } else {
            None
        };
        let policy_digest = policy.digest();

        let verify_one = |record: &BundleRegistryRecord| -> VerifiedRowOutcome {
            match decode_record(record) {
                Ok(mut prepared) => {
                    let verified_tier = if record.trust_tier == TrustTier::Official {
                        root_bundle
                            .as_ref()
                            .map_or(TrustTier::Local, |(verifier, _)| {
                                record.verify_stored_trust_in(
                                    archive_cache_dir.as_deref(),
                                    verifier,
                                    &policy,
                                )
                            })
                    } else {
                        record.trust_tier
                    };
                    prepared.set_verified_trust(verified_tier);

                    let root_digest = root_bundle.as_ref().map(|(_, digest)| *digest);
                    let native = extract_native_library(&native_cache_dir, &prepared.bundles()[0]);
                    let stripped =
                        crate::bundle::without_native_library_payload(&prepared.bundles()[0]);
                    let cache_entry = match native {
                        Ok(meta) => build_fast_cache_entry_for_record(
                            record,
                            &prepared.bundles()[0],
                            Some(&stripped),
                            verified_tier,
                            policy_digest,
                            root_digest,
                            meta,
                        )
                        .map(Box::new),
                        Err(error) => {
                            tracing::warn!(
                                bundle_id = %record.bundle_id,
                                error = %error,
                                "failed to extract native library during fast-cache backfill"
                            );
                            None
                        }
                    };
                    let lightweight = if cache_entry.is_some()
                        || crate::bundle::native_library_identity(&prepared.bundles()[0]).is_none()
                    {
                        PreparedCatalog::from_verified_manifest_bundle(
                            stripped,
                            prepared.digest().to_owned(),
                            verified_tier,
                        )
                        .unwrap_or_else(|_| prepared.without_native_library_payload())
                    } else {
                        prepared
                    };
                    VerifiedRowOutcome::Readable {
                        bundle_id: record.bundle_id.clone(),
                        catalog: lightweight,
                        source_digest: record.source_digest,
                        verified_tier,
                        archive_sha256: record.archive_sha256,
                        cache_entry,
                    }
                }
                Err(error) => VerifiedRowOutcome::Unreadable(unreadable_record_ref(record, &error)),
            }
        };

        let workers = records.len().min(parallel_verify_workers());
        if workers <= 1 {
            return records.iter().map(verify_one).collect();
        }

        let next = AtomicUsize::new(0);
        let slots: Vec<std::sync::Mutex<Option<VerifiedRowOutcome>>> = (0..records.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let next = &next;
                let slots = &slots;
                let records = &records;
                let verify_one = &verify_one;
                scope.spawn(move || {
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(record) = records.get(idx) else {
                            break;
                        };
                        let outcome = verify_one(record);
                        *slots[idx]
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
                    }
                });
            }
        });
        slots
            .into_iter()
            .filter_map(|cell| {
                cell.into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect()
    })
    .await
    .map_err(|error| data_err(format!("bundle verification worker failed: {error}")))
}

fn build_fast_cache_entry_for_record(
    record: &BundleRegistryRecord,
    bundle: &Bundle,
    stripped_bundle: Option<&Bundle>,
    verified_tier: TrustTier,
    policy_digest: [u8; 32],
    root_digest: Option<[u8; 32]>,
    native: Option<ExtractedNativeMeta>,
) -> Option<FastCacheEntry> {
    if record.trust_tier == TrustTier::Official && root_digest.is_none() {
        return None;
    }
    let prepared_len = i64::try_from(record.prepared_bytes.len()).ok()?;
    let archive_len = match &record.signed_archive {
        Some(archive) => Some(i64::try_from(archive.len()).ok()?),
        None => None,
    };
    let owned_stripped;
    let stripped = match stripped_bundle {
        Some(s) => s,
        None => {
            owned_stripped = crate::bundle::without_native_library_payload(bundle);
            &owned_stripped
        }
    };
    let manifest_bytes = serde_json::to_vec(stripped).ok()?;
    let cli_json = serde_json::to_vec(bundle.cli()).ok()?;
    let requires_json = serde_json::to_vec(bundle.requires()).ok()?;
    let sigstore_sha256 = record
        .sigstore_bundle_json
        .as_deref()
        .map(|json| Sha256::digest(json.as_bytes()).into());
    Some(FastCacheEntry {
        bundle_id: record.bundle_id.clone(),
        version: record.version.clone(),
        publisher: record.publisher.clone(),
        source_digest: record.source_digest,
        prepared_digest: record.prepared_digest.clone(),
        prepared_len,
        archive_len,
        claimed_trust_tier: record.trust_tier,
        verified_trust_tier: verified_tier,
        archive_sha256: record.archive_sha256,
        sigstore_sha256,
        policy_digest: (record.trust_tier == TrustTier::Official).then_some(policy_digest),
        root_digest: (record.trust_tier == TrustTier::Official)
            .then_some(root_digest)
            .flatten(),
        format_version: i64::from(bundle.format_version),
        manifest_bytes,
        cli_json,
        requires_json,
        overrides: bundle.overrides().map(ToOwned::to_owned),
        native,
    })
}

async fn write_fast_cache_entry(
    tx: &mut Transaction<'_, Sqlite>,
    entry: &FastCacheEntry,
) -> Result<(), BundleRegistryError> {
    sqlx::query(
        "INSERT INTO bundle_fast_cache
            (bundle_id, version, publisher, source_digest, prepared_digest,
             prepared_len, archive_len, claimed_trust_tier, verified_trust_tier,
             archive_sha256, sigstore_sha256, policy_digest, root_digest,
             format_version, manifest_bytes, cli_json, requires_json, overrides,
             native_sha256, native_size, native_mtime_secs, native_mtime_nanos, native_ino)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(bundle_id) DO UPDATE SET
            version = excluded.version,
            publisher = excluded.publisher,
            source_digest = excluded.source_digest,
            prepared_digest = excluded.prepared_digest,
            prepared_len = excluded.prepared_len,
            archive_len = excluded.archive_len,
            claimed_trust_tier = excluded.claimed_trust_tier,
            verified_trust_tier = excluded.verified_trust_tier,
            archive_sha256 = excluded.archive_sha256,
            sigstore_sha256 = excluded.sigstore_sha256,
            policy_digest = excluded.policy_digest,
            root_digest = excluded.root_digest,
            format_version = excluded.format_version,
            manifest_bytes = excluded.manifest_bytes,
            cli_json = excluded.cli_json,
            requires_json = excluded.requires_json,
            overrides = excluded.overrides,
            native_sha256 = excluded.native_sha256,
            native_size = excluded.native_size,
            native_mtime_secs = excluded.native_mtime_secs,
            native_mtime_nanos = excluded.native_mtime_nanos,
            native_ino = excluded.native_ino",
    )
    .bind(&entry.bundle_id)
    .bind(&entry.version)
    .bind(&entry.publisher)
    .bind(entry.source_digest.as_slice())
    .bind(&entry.prepared_digest)
    .bind(entry.prepared_len)
    .bind(entry.archive_len)
    .bind(trust_tier_label(entry.claimed_trust_tier))
    .bind(trust_tier_label(entry.verified_trust_tier))
    .bind(entry.archive_sha256.as_ref().map(<[u8; 32]>::as_slice))
    .bind(entry.sigstore_sha256.as_ref().map(<[u8; 32]>::as_slice))
    .bind(entry.policy_digest.as_ref().map(<[u8; 32]>::as_slice))
    .bind(entry.root_digest.as_ref().map(<[u8; 32]>::as_slice))
    .bind(entry.format_version)
    .bind(&entry.manifest_bytes)
    .bind(&entry.cli_json)
    .bind(&entry.requires_json)
    .bind(&entry.overrides)
    .bind(entry.native.as_ref().map(|meta| meta.sha256.as_str()))
    .bind(entry.native.as_ref().map(|meta| meta.size))
    .bind(entry.native.as_ref().map(|meta| meta.mtime_secs))
    .bind(entry.native.as_ref().map(|meta| meta.mtime_nanos))
    .bind(entry.native.as_ref().map(|meta| meta.ino))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn write_fast_cache_entry_guarded(
    tx: &mut Transaction<'_, Sqlite>,
    entry: &FastCacheEntry,
) -> Result<(), BundleRegistryError> {
    let matches: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM installed_bundle
         WHERE bundle_id = ?
           AND version = ?
           AND publisher = ?
           AND source_digest = ?
           AND prepared_digest = ?
           AND length(prepared_bytes) = ?
           AND length(signed_archive) IS ?",
    )
    .bind(&entry.bundle_id)
    .bind(&entry.version)
    .bind(&entry.publisher)
    .bind(entry.source_digest.as_slice())
    .bind(&entry.prepared_digest)
    .bind(entry.prepared_len)
    .bind(entry.archive_len)
    .fetch_optional(&mut **tx)
    .await?;
    if matches.is_some() {
        write_fast_cache_entry(tx, entry).await?;
    }
    Ok(())
}

fn unreadable_record_ref(
    record: &BundleRegistryRecord,
    error: &str,
) -> UnreadableBundleRegistryRecord {
    UnreadableBundleRegistryRecord {
        bundle_id: record.bundle_id.clone(),
        version: record.version.clone(),
        publisher: record.publisher.clone(),
        error: format!("{error}; please reinstall the bundle with `hya bundle install`"),
    }
}

fn decode_record(r: &BundleRegistryRecord) -> Result<PreparedCatalog, String> {
    let p = PreparedCatalog::decode(&r.prepared_bytes, &r.prepared_digest)
        .map_err(|e| e.to_string())?;
    let [b] = p.bundles() else {
        return Err("prepared catalog must contain exactly one bundle".into());
    };
    let id = b.identity();
    if id.id != r.bundle_id || id.version != r.version || id.publisher != r.publisher {
        return Err("registry metadata does not match the prepared catalog".into());
    }
    Ok(p)
}

fn is_native(b: &Bundle) -> bool {
    b.runtime()
        .is_some_and(|rt| rt.kind == PreparedRuntimeKind::Native)
}

fn validate_provenance(
    c: &BundleInstallCandidate,
    p: Option<&BundleInstallProvenance>,
) -> Result<(), BundleRegistryError> {
    let Some(p) = p else {
        return Ok(());
    };
    if p.archive_sha256 != c.source_digest {
        return Err(data_err(
            "signed archive does not match the install candidate",
        ));
    }
    if p.verified_prepared_digest.as_deref() == Some(c.prepared_digest.as_str()) {
        return Ok(());
    }
    let loaded_archive;
    let archive_bytes: &[u8] = match &p.archive {
        ProvenanceArchive::Inline(bytes) => bytes,
        ProvenanceArchive::Externalized { dir, len } => {
            loaded_archive = load_signed_archive(dir, &p.archive_sha256).map_err(data_err)?;
            if loaded_archive.len() != *len
                || Sha256::digest(&loaded_archive)[..] != p.archive_sha256
            {
                return Err(data_err(
                    "signed archive does not match the install candidate",
                ));
            }
            &loaded_archive
        }
    };
    if inspect_public_package_prepared_only(archive_bytes)?.bytes() != c.prepared_bytes {
        return Err(data_err(
            "signed archive does not match the install candidate",
        ));
    }
    Ok(())
}

fn decode_candidate(
    resv: &[&str],
    c: &BundleInstallCandidate,
) -> Result<Bundle, BundleRegistryError> {
    let p = PreparedCatalog::decode(&c.prepared_bytes, &c.prepared_digest)?;
    let [inc] = p.bundles() else {
        return Err(data_err(
            "install candidate must contain exactly one mutable installed bundle",
        ));
    };
    check_reserved_agents(inc, resv)?;
    Ok(inc.clone())
}

fn decode_generation(g: i64) -> Result<u64, BundleRegistryError> {
    u64::try_from(g).map_err(|_| data_err(format!("invalid bundle registry generation `{g}`")))
}

fn setup_busy(e: &BundleRegistryError) -> bool {
    match e {
        BundleRegistryError::Sqlite(s) => is_sqlite_busy(s),
        BundleRegistryError::Migrate(m) => {
            matches!(m.as_ref(), sqlx::migrate::MigrateError::Execute(s) | sqlx::migrate::MigrateError::ExecuteMigration(s, _) if is_sqlite_busy(s))
        }
        _ => false,
    }
}

fn is_sqlite_busy(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.code().and_then(|c| c.parse::<u32>().ok()).is_some_and(|c| matches!(c & 0xff, 5 | 6)))
}

fn is_memory_db(path: &str) -> bool {
    path == ":memory:"
        || path.starts_with(":memory:")
        || path.starts_with("file::memory:")
        || path.contains("mode=memory")
}

pub(crate) fn user_registry_cache_dirs() -> (PathBuf, Option<PathBuf>) {
    let path = crate::app::bundle_registry_path()
        .to_string_lossy()
        .into_owned();
    (
        resolve_native_cache_dir(&path),
        resolve_archive_cache_dir(&path),
    )
}

fn resolve_native_cache_dir(path: &str) -> PathBuf {
    if is_memory_db(path) {
        crate::bundle::default_native_cache_dir()
    } else {
        Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(crate::bundle::default_native_cache_dir, |p| {
                p.join("native")
            })
    }
}

fn resolve_archive_cache_dir(path: &str) -> Option<PathBuf> {
    if is_memory_db(path) {
        None
    } else {
        Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("archives"))
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    unsafe { libc::geteuid() }
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| e.to_string())?;
        }
        let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if !meta.file_type().is_dir() {
            return Err(format!("{} is not a regular directory", dir.display()));
        }
        if meta.uid() != current_euid() {
            return Err(format!("{} is not owned by current user", dir.display()));
        }
        if (meta.mode() & 0o077) != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    Ok(())
}

fn archive_path_in(dir: &Path, sha: &[u8; 32]) -> PathBuf {
    dir.join(format!("{}.hyabundle", hex::encode(sha)))
}

fn externalize_or_keep_archive(
    archive_cache_dir: Option<&Path>,
    sha: &[u8; 32],
    archive: Vec<u8>,
) -> Option<Vec<u8>> {
    let Some(dir) = archive_cache_dir else {
        return Some(archive);
    };
    match store_signed_archive(dir, sha, &archive) {
        Ok(()) => None,
        Err(error) => {
            tracing::warn!(
                dir = %dir.display(),
                error = %error,
                "failed to externalize signed archive; keeping inline in SQLite"
            );
            Some(archive)
        }
    }
}

fn store_signed_archive(dir: &Path, sha: &[u8; 32], bytes: &[u8]) -> Result<(), String> {
    ensure_private_dir(dir)?;
    let dest = archive_path_in(dir, sha);
    if verify_external_archive_len(dir, sha, bytes.len())
        && sha256_file_bytes(&dest).is_ok_and(|d| d == *sha)
    {
        return Ok(());
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".archive-")
        .tempfile_in(dir)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut tmp, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    tmp.persist(&dest).map_err(|e| e.error.to_string())?;
    Ok(())
}

fn verify_external_archive_stat(dir: &Path, sha: &[u8; 32]) -> bool {
    let dest = archive_path_in(dir, sha);
    let Ok(meta) = std::fs::symlink_metadata(&dest) else {
        return false;
    };
    if !meta.file_type().is_file()
        || meta.len() == 0
        || meta.len() > crate::bundle::PUBLIC_PACKAGE_MAX_BYTES as u64
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != current_euid() || (meta.mode() & 0o077) != 0 {
            return false;
        }
    }
    true
}

fn verify_external_archive_len(dir: &Path, sha: &[u8; 32], expected_len: usize) -> bool {
    let dest = archive_path_in(dir, sha);
    let Ok(meta) = std::fs::symlink_metadata(&dest) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != expected_len as u64 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != current_euid() || (meta.mode() & 0o077) != 0 {
            return false;
        }
    }
    true
}

fn load_signed_archive(dir: &Path, sha: &[u8; 32]) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let dest = archive_path_in(dir, sha);
    let meta = std::fs::symlink_metadata(&dest).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", dest.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != current_euid() {
            return Err(format!("{} is not owned by current user", dest.display()));
        }
        if (meta.mode() & 0o077) != 0 {
            return Err(format!("{} has unsafe permissions", dest.display()));
        }
    }
    let max = crate::bundle::PUBLIC_PACKAGE_MAX_BYTES as u64;
    if meta.len() > max {
        return Err(format!("{} exceeds archive size limit", dest.display()));
    }
    let mut out = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    std::fs::File::open(&dest)
        .map_err(|e| e.to_string())?
        .take(max + 1)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    if out.len() > crate::bundle::PUBLIC_PACKAGE_MAX_BYTES {
        return Err(format!("{} exceeds archive size limit", dest.display()));
    }
    Ok(out)
}

fn read_extracted_meta(path: &Path, sha256_lower: &str) -> Result<ExtractedNativeMeta, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("stat extracted native library {}: {error}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "extracted native library {} is not a regular file",
            path.display()
        ));
    }
    let size = i64::try_from(meta.len())
        .map_err(|_| format!("native library size exceeds i64: {}", path.display()))?;
    #[cfg(unix)]
    let (mtime_secs, mtime_nanos, ino) = {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != current_euid() {
            return Err(format!(
                "extracted native library {} is not owned by current user",
                path.display()
            ));
        }
        if (meta.mode() & 0o077) != 0 {
            return Err(format!(
                "extracted native library {} has unsafe permissions {:o}",
                path.display(),
                meta.mode() & 0o777
            ));
        }
        let ino = i64::try_from(meta.ino()).unwrap_or(0);
        (meta.mtime(), meta.mtime_nsec(), ino)
    };
    #[cfg(not(unix))]
    let (mtime_secs, mtime_nanos, ino) = {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        match modified {
            Some(dur) => (
                i64::try_from(dur.as_secs()).unwrap_or(0),
                i64::from(dur.subsec_nanos()),
                0,
            ),
            None => (0, 0, 0),
        }
    };
    Ok(ExtractedNativeMeta {
        sha256: sha256_lower.to_owned(),
        size,
        mtime_secs,
        mtime_nanos,
        ino,
    })
}

fn verify_extracted_native_fast(cache_dir: &Path, expected: &ExtractedNativeMeta) -> bool {
    let Some(path) = crate::bundle::native_library_path_in(cache_dir, &expected.sha256) else {
        return false;
    };
    let Ok(actual) = read_extracted_meta(&path, &expected.sha256) else {
        return false;
    };
    actual.size == expected.size
        && actual.mtime_secs == expected.mtime_secs
        && actual.mtime_nanos == expected.mtime_nanos
        && actual.ino == expected.ino
}

fn sha256_file_bytes(path: &Path) -> Result<[u8; 32], String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("open {} for sha256: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| format!("read {} for sha256: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().into())
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    sha256_file_bytes(path).map(hex::encode)
}

fn extract_native_library_from_files(
    cache_dir: &Path,
    bundle: &Bundle,
    files: &[crate::bundle::SourceFile],
) -> Result<Option<ExtractedNativeMeta>, String> {
    let Some((lp, sha)) = crate::bundle::native_library_identity(bundle) else {
        return Ok(None);
    };
    let sha_lower = sha.to_ascii_lowercase();
    let dest = crate::bundle::native_library_path_in(cache_dir, &sha_lower)
        .ok_or_else(|| format!("invalid native library sha256 `{sha}`"))?;
    ensure_private_dir(cache_dir)?;
    if let Ok(meta) = read_extracted_meta(&dest, &sha_lower)
        && sha256_file_hex(&dest).is_ok_and(|d| d == sha_lower)
    {
        return Ok(Some(meta));
    }
    let Some(file) = files.iter().find(|f| f.path() == lp) else {
        return extract_native_library(cache_dir, bundle);
    };
    let bytes = file.bytes();
    if !crate::bundle::validation::digest_bytes(bytes).eq_ignore_ascii_case(&sha_lower) {
        return Err(format!("native library `{lp}` digest mismatch"));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".native-")
        .tempfile_in(cache_dir)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut tmp, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    tmp.persist(&dest).map_err(|e| e.error.to_string())?;
    read_extracted_meta(&dest, &sha_lower).map(Some)
}

fn extract_native_library(
    cache_dir: &Path,
    bundle: &Bundle,
) -> Result<Option<ExtractedNativeMeta>, String> {
    let Some((lp, sha)) = crate::bundle::native_library_identity(bundle) else {
        return Ok(None);
    };
    let sha_lower = sha.to_ascii_lowercase();
    let dest = crate::bundle::native_library_path_in(cache_dir, &sha_lower)
        .ok_or_else(|| format!("invalid native library sha256 `{sha}`"))?;
    ensure_private_dir(cache_dir)?;
    if let Ok(meta) = read_extracted_meta(&dest, &sha_lower)
        && sha256_file_hex(&dest).is_ok_and(|d| d == sha_lower)
    {
        return Ok(Some(meta));
    }
    let res = bundle
        .extensions()
        .iter()
        .find(|r| r.source_path == lp && r.binary_base64.is_some())
        .ok_or_else(|| format!("missing embedded native library `{lp}`"))?;
    let bytes = res.source_bytes().map_err(|e| e.to_string())?;
    if !crate::bundle::validation::digest_bytes(&bytes).eq_ignore_ascii_case(&sha_lower) {
        return Err(format!("native library `{lp}` digest mismatch"));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".native-")
        .tempfile_in(cache_dir)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut tmp, &bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    tmp.persist(&dest).map_err(|e| e.error.to_string())?;
    read_extracted_meta(&dest, &sha_lower).map(Some)
}

async fn begin_immediate(
    pool: &sqlx::SqlitePool,
) -> Result<Transaction<'static, Sqlite>, BundleRegistryError> {
    pool.begin_with("BEGIN IMMEDIATE").await.map_err(|e| {
        if is_sqlite_busy(&e) {
            BundleRegistryError::BundleRegistryBusy
        } else {
            e.into()
        }
    })
}

async fn delete_bundle_rows(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
) -> Result<u64, BundleRegistryError> {
    let n = sqlx::query("DELETE FROM installed_bundle WHERE bundle_id = ?")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM bundle_disabled WHERE bundle_id = ?")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(n)
}

async fn write_registry_record(
    tx: &mut Transaction<'_, Sqlite>,
    r: BundleRegistryRecord,
) -> Result<(), BundleRegistryError> {
    sqlx::query("INSERT INTO installed_bundle (bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at, trust_tier, archive_sha256, sigstore_bundle_json, signed_archive) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(bundle_id) DO UPDATE SET version = excluded.version, publisher = excluded.publisher, source_digest = excluded.source_digest, prepared_digest = excluded.prepared_digest, prepared_bytes = excluded.prepared_bytes, installed_at = excluded.installed_at, trust_tier = excluded.trust_tier, archive_sha256 = excluded.archive_sha256, sigstore_bundle_json = excluded.sigstore_bundle_json, signed_archive = excluded.signed_archive")
        .bind(r.bundle_id)
        .bind(r.version)
        .bind(r.publisher)
        .bind(r.source_digest.to_vec())
        .bind(r.prepared_digest)
        .bind(r.prepared_bytes)
        .bind(r.installed_at)
        .bind(trust_tier_label(r.trust_tier))
        .bind(r.archive_sha256.map(|s| s.to_vec()))
        .bind(r.sigstore_bundle_json)
        .bind(r.signed_archive)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn advance_generation(
    tx: &mut Transaction<'_, Sqlite>,
    current: u64,
) -> Result<u64, BundleRegistryError> {
    let next = current
        .checked_add(1)
        .ok_or_else(|| data_err("bundle registry generation overflow"))?;
    let stored = i64::try_from(next)
        .map_err(|_| data_err("bundle registry generation exceeds SQLite range"))?;
    if sqlx::query("UPDATE bundle_registry_generation SET generation = ? WHERE singleton = 1")
        .bind(stored)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        != 1
    {
        return Err(data_err("bundle registry generation row is missing"));
    }
    Ok(next)
}

async fn refuse<T>(
    tx: Transaction<'_, Sqlite>,
    err: BundleRegistryError,
) -> Result<T, BundleRegistryError> {
    tx.rollback().await?;
    Err(err)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn native_cli_candidate(
        id: &str,
        ver: &str,
        cli_name: &str,
        lib_bytes: &[u8],
        source_digest: [u8; 32],
    ) -> (PreparedCatalog, BundleInstallCandidate) {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: {ver}, publisher: test }}\nruntime: {{ kind: native, abi_version: 3, library: native/libdemo.so, capabilities: [apis] }}\ncli: [{{ name: {cli_name}, about: Fast CLI, api: status }}]\n"
        );
        let prep = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            id,
            vec![
                crate::bundle::SourceFile::new("bundle.yaml", manifest.into_bytes()),
                crate::bundle::SourceFile::new("native/libdemo.so", lib_bytes),
            ],
        ))
        .unwrap();
        let cand = BundleInstallCandidate {
            source_digest,
            prepared_digest: prep.digest().into(),
            prepared_bytes: prep.bytes().to_vec(),
            installed_at: 1,
        };
        (prep, cand)
    }

    fn agent_candidate(
        id: &str,
        ver: &str,
        ns: &str,
        agent: &str,
        requires: Option<&str>,
        source_digest: [u8; 32],
    ) -> BundleInstallCandidate {
        let req_line = requires
            .map(|r| format!("requires: [{r}]\n"))
            .unwrap_or_default();
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: {ver}, publisher: test }}\nnamespace: {ns}\n{req_line}agents:\n  - {{ id: {agent}, role: subagent, prompt: prompts/a.md }}\n"
        );
        let prep = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            id,
            vec![
                crate::bundle::SourceFile::new("bundle.yaml", manifest.into_bytes()),
                crate::bundle::SourceFile::new("prompts/a.md", b"Agent prompt.\n".as_slice()),
            ],
        ))
        .unwrap();
        BundleInstallCandidate {
            source_digest,
            prepared_digest: prep.digest().into(),
            prepared_bytes: prep.bytes().to_vec(),
            installed_at: 10,
        }
    }

    #[tokio::test]
    async fn registry_disabled_native_extract_and_descriptors()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let reg =
            BundleRegistry::connect(&dir.path().join("registry.sqlite3").to_string_lossy()).await?;
        let (lib_bytes, lib_sha) = (
            b"\x7fELF-native-fixture",
            crate::bundle::validation::digest_bytes(b"\x7fELF-native-fixture"),
        );
        let (prep, cand) =
            native_cli_candidate("test/native", "1.0.0", "demo-fast", lib_bytes, [1; 32]);
        reg.install(&[], NamespaceInstallPolicy::DenyConflicts, cand)
            .await?;
        let extracted = reg.native_library_path(&lib_sha).unwrap();
        assert_eq!(std::fs::read(&extracted)?, lib_bytes);

        // Install populated bundle_fast_cache immediately.
        let cached_count: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&reg.pool)
            .await?;
        assert_eq!(cached_count, 1);

        let (g, cats, unrd) = reg.verified_catalogs().await?;
        assert_eq!((g, cats.len(), unrd.len()), (1, 1, 0));
        assert!(
            cats[0].bundles()[0]
                .extensions()
                .iter()
                .find(|r| r.source_path == "native/libdemo.so")
                .unwrap()
                .binary_base64
                .is_none()
        );
        assert_eq!(
            reg.verified_cli_entries().await?[0].cli[0].name,
            "demo-fast"
        );

        // Clearing bundle_fast_cache and deleting extracted .so lazily backfills both.
        sqlx::query("DELETE FROM bundle_fast_cache")
            .execute(&reg.pool)
            .await?;
        std::fs::remove_file(&extracted)?;
        assert!(!extracted.exists());
        let (_, backfilled, unrd) = reg.verified_catalogs().await?;
        assert_eq!((backfilled.len(), unrd.len()), (1, 0));
        assert_eq!(std::fs::read(&extracted)?, lib_bytes);
        let cached_after: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&reg.pool)
            .await?;
        assert_eq!(cached_after, 1);

        // Tampering with extracted .so invalidates fast check and re-extracts original bytes.
        std::fs::write(&extracted, b"tampered-native-bytes")?;
        let (_, recovered, unrd) = reg.verified_catalogs().await?;
        assert_eq!((recovered.len(), unrd.len()), (1, 0));
        assert_eq!(std::fs::read(&extracted)?, lib_bytes);

        reg.store_native_descriptor("test/native", prep.digest(), b"pb")
            .await?;
        assert_eq!(
            reg.cached_native_descriptor("test/native", prep.digest())
                .await?,
            Some(b"pb".to_vec())
        );
        reg.set_bundle_enabled("test/native", false).await?;
        assert!(reg.disabled_bundle_ids().await?.contains("test/native"));
        reg.uninstall("test/native").await?;
        assert!(reg.disabled_bundle_ids().await?.is_empty());
        let cached_after_uninstall: i64 =
            sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
                .fetch_one(&reg.pool)
                .await?;
        assert_eq!(cached_after_uninstall, 0);
        Ok(())
    }

    #[tokio::test]
    async fn sql_tamper_triggers_invalidate_fast_cache_and_demote()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let reg =
            BundleRegistry::connect(&dir.path().join("registry.sqlite3").to_string_lossy()).await?;
        let (prep, cand) = native_cli_candidate(
            "test/tamper",
            "1.0.0",
            "tamper-cli",
            b"\x7fELF-tamper",
            [2; 32],
        );
        reg.install(&[], NamespaceInstallPolicy::DenyConflicts, cand)
            .await?;
        reg.store_native_descriptor("test/tamper", prep.digest(), b"desc")
            .await?;

        // Escalating trust_tier via SQL fires trigger and verified_catalogs demotes to Local.
        sqlx::query("UPDATE installed_bundle SET trust_tier = 'official' WHERE bundle_id = ?")
            .bind("test/tamper")
            .execute(&reg.pool)
            .await?;
        let cache_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&reg.pool)
            .await?;
        let desc_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_native_descriptor")
            .fetch_one(&reg.pool)
            .await?;
        assert_eq!((cache_rows, desc_rows), (0, 0));
        let (_, cats, unrd) = reg.verified_catalogs().await?;
        assert_eq!((cats.len(), unrd.len()), (1, 0));
        let bcat = BundleCatalog::from_verified_catalogs(&[&cats[0]])?;
        assert!(!bcat.is_official("test/tamper"));
        let (_, summaries) = reg.installed_summaries().await?;
        assert_eq!(summaries["test/tamper"].trust_tier, TrustTier::Local);
        assert_eq!(summaries["test/tamper"].bundle.identity().id, "test/tamper");

        // Corrupting prepared_bytes fires trigger and reports unreadable in snapshot and verified_catalogs.
        sqlx::query("UPDATE installed_bundle SET prepared_bytes = ? WHERE bundle_id = ?")
            .bind(vec![0_u8])
            .bind("test/tamper")
            .execute(&reg.pool)
            .await?;
        let snap = reg.snapshot().await?;
        assert!(snap.bundles.is_empty());
        assert_eq!(snap.unreadable.len(), 1);
        let (_, cats, unrd) = reg.verified_catalogs().await?;
        assert!(cats.is_empty());
        assert_eq!(unrd.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn batch_install_is_atomic_idempotent_and_populates_fast_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let reg =
            BundleRegistry::connect(&dir.path().join("registry.sqlite3").to_string_lossy()).await?;
        let base = agent_candidate("test/base", "1.0.0", "base", "base-agent", None, [0x10; 32]);
        let child = agent_candidate(
            "test/child",
            "1.0.0",
            "child",
            "child-agent",
            Some("test/base"),
            [0x20; 32],
        );
        let (_, native) = native_cli_candidate(
            "test/nat",
            "1.0.0",
            "nat-cli",
            b"\x7fELF-batch-nat",
            [0x30; 32],
        );

        let plans = reg
            .plan_install_batch(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                &[child.clone(), base.clone(), native.clone()],
            )
            .await?;
        assert_eq!(plans.len(), 3);
        assert!(
            plans
                .iter()
                .all(|p| p.action == BundleInstallAction::Install)
        );

        let outcomes = reg
            .install_batch_with_provenance(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                vec![
                    (child.clone(), None),
                    (base.clone(), None),
                    (native.clone(), None),
                ],
            )
            .await?;
        assert_eq!(
            outcomes,
            vec![
                BundleInstallOutcome::Installed { generation: 1 },
                BundleInstallOutcome::Installed { generation: 1 },
                BundleInstallOutcome::Installed { generation: 1 },
            ]
        );
        let cached: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&reg.pool)
            .await?;
        assert_eq!(cached, 3);
        let wal_path = dir.path().join("registry.sqlite3-wal");
        let wal_len = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(
            wal_len, 0,
            "batch install should truncate SQLite WAL so subsequent reads avoid WAL recovery"
        );

        // Idempotent batch re-install does not advance generation.
        let repeat = reg
            .install_batch_with_provenance(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                vec![(base.clone(), None), (child.clone(), None), (native, None)],
            )
            .await?;
        assert_eq!(
            repeat,
            vec![
                BundleInstallOutcome::Unchanged { generation: 1 },
                BundleInstallOutcome::Unchanged { generation: 1 },
                BundleInstallOutcome::Unchanged { generation: 1 },
            ]
        );
        assert_eq!(reg.generation().await?, 1);

        // Batch conflict rolls back entire batch (zero partial installs).
        let ok_new = agent_candidate("test/ok", "1.0.0", "okns", "ok-agent", None, [0x40; 32]);
        let bad_conflict =
            agent_candidate("test/bad", "1.0.0", "base", "bad-agent", None, [0x50; 32]);
        let err = reg
            .install_batch_with_provenance(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                vec![(ok_new, None), (bad_conflict, None)],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BundleRegistryError::NamespaceConflict { .. }));
        assert_eq!(reg.generation().await?, 1);
        let (generation, summaries) = reg.installed_summaries().await?;
        assert_eq!(generation, 1);
        assert_eq!(summaries.len(), 3);
        assert!(!summaries.contains_key("test/ok"));
        assert_eq!(summaries["test/nat"].native_abi_major, Some(3));
        Ok(())
    }

    #[tokio::test]
    async fn external_archive_storage_and_memory_fallback() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let reg =
            BundleRegistry::connect(&dir.path().join("registry.sqlite3").to_string_lossy()).await?;
        let source = crate::bundle::BundleSource::new(
            "test/arch",
            vec![crate::bundle::SourceFile::new(
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: test/arch, version: 1.0.0, publisher: test }\n".as_slice(),
            )],
        );
        let archive = crate::bundle_tooling::write_public_package(&source)?;
        let sha: [u8; 32] = Sha256::digest(&archive).into();
        let prep = inspect_public_package_prepared_only(&archive)?;
        let cand = BundleInstallCandidate {
            source_digest: sha,
            prepared_digest: prep.digest().into(),
            prepared_bytes: prep.bytes().to_vec(),
            installed_at: 42,
        };
        let prov = BundleInstallProvenance {
            archive: ProvenanceArchive::Inline(archive.clone()),
            archive_sha256: sha,
            sigstore_bundle_json: "{}".into(),
            trust_tier: TrustTier::Official,
            root_digest: [0xaa; 32],
            verified_prepared_digest: Some(prep.digest().into()),
        };
        // Fast provenance validation succeeds when verified_prepared_digest matches.
        validate_provenance(&cand, Some(&prov))?;
        // Mismatched source_digest is rejected even if verified_prepared_digest matches.
        let mut wrong_cand = cand.clone();
        wrong_cand.source_digest = [0xff; 32];
        assert!(validate_provenance(&wrong_cand, Some(&prov)).is_err());
        // Without verified_prepared_digest, falls back to inspect_public_package_prepared_only.
        let mut unverified_prov = prov.clone();
        unverified_prov.verified_prepared_digest = None;
        validate_provenance(&cand, Some(&unverified_prov))?;

        // File-backed install externalizes signed_archive to archives/<sha>.hyabundle.
        reg.install_with_provenance(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            cand.clone(),
            Some(prov.clone()),
        )
        .await?;
        let inline_len: Option<i64> = sqlx::query_scalar(
            "SELECT length(signed_archive) FROM installed_bundle WHERE bundle_id = 'test/arch'",
        )
        .fetch_one(&reg.pool)
        .await?;
        assert_eq!(inline_len, None);
        let arch_path = dir
            .path()
            .join("archives")
            .join(format!("{}.hyabundle", hex::encode(sha)));
        assert_eq!(std::fs::read(&arch_path)?, archive);

        // Deleting the external archive invalidates even a populated fast cache and demotes to Local.
        let (_, cats_before, _) = reg.verified_catalogs().await?;
        assert_eq!(cats_before.len(), 1);
        std::fs::remove_file(&arch_path)?;
        assert!(!verify_external_archive_stat(
            &dir.path().join("archives"),
            &sha
        ));
        let (_, cats_missing, _) = reg.verified_catalogs().await?;
        assert_eq!(cats_missing.len(), 1);
        assert!(
            !BundleCatalog::from_verified_catalogs(&[&cats_missing[0]])?.is_official("test/arch")
        );

        // Corrupting inline signed_archive via SQL triggers cache invalidation and demotes to Local.
        std::fs::write(&arch_path, &archive)?;
        sqlx::query("UPDATE installed_bundle SET signed_archive = ? WHERE bundle_id = 'test/arch'")
            .bind(b"tampered-inline-archive".as_slice())
            .execute(&reg.pool)
            .await?;
        let cache_after_tamper: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&reg.pool)
            .await?;
        assert_eq!(cache_after_tamper, 0);
        let snap_tampered = reg.snapshot_with_catalogs().await?;
        assert_eq!(snap_tampered.bundles[0].trust_tier, TrustTier::Local);

        // Uninstalling removes the unreferenced external archive file.
        reg.uninstall("test/arch").await?;
        assert!(!arch_path.exists());

        // Pre-externalized provenance + VerifiedInstallCandidate drops in-memory archive bytes
        // before commit and installs cleanly via install_batch_verified.
        let mut pre_ext_prov = prov.clone();
        let arch_dir = dir.path().join("archives");
        assert!(pre_ext_prov.externalize_into(&arch_dir));
        assert!(pre_ext_prov.archive_bytes().is_none());
        assert_eq!(pre_ext_prov.archive_len(), archive.len());
        let verified_cand = VerifiedInstallCandidate::from_prepared(
            sha,
            &prep,
            &[],
            43,
            Some(&reg.native_cache_dir()),
        )?;
        let outcomes = reg
            .install_batch_verified(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                vec![(verified_cand, Some(pre_ext_prov))],
            )
            .await?;
        assert_eq!(outcomes.len(), 1);
        let inline_after_pre_ext: Option<i64> = sqlx::query_scalar(
            "SELECT length(signed_archive) FROM installed_bundle WHERE bundle_id = 'test/arch'",
        )
        .fetch_one(&reg.pool)
        .await?;
        assert_eq!(inline_after_pre_ext, None);
        assert_eq!(std::fs::read(&arch_path)?, archive);
        reg.uninstall("test/arch").await?;

        // In-memory registry keeps signed_archive inline in SQLite.
        let mem = BundleRegistry::connect(":memory:").await?;
        mem.install_with_provenance(&[], NamespaceInstallPolicy::DenyConflicts, cand, Some(prov))
            .await?;
        let mem_inline_len: Option<i64> = sqlx::query_scalar(
            "SELECT length(signed_archive) FROM installed_bundle WHERE bundle_id = 'test/arch'",
        )
        .fetch_one(&mem.pool)
        .await?;
        assert_eq!(mem_inline_len, Some(archive.len() as i64));
        Ok(())
    }
}
