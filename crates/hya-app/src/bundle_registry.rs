//! Durable installed-bundle registry (separate SQLite DB from the session store).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hya_bundle::{
    Bundle, BundleCatalog, CliCommand, PreparedCatalog, inspect_public_package,
    inspect_public_package_prepared_only,
};
use hya_bundle_trust::{
    BundleVerifier, OfficialPolicy, TrustTier, TrustedRoot, verify_artifact_bundle,
};
use sha2::{Digest, Sha256};

pub use crate::bundle_install::{
    BundleInstallAction, BundleInstallPlan, InstallScope, NamespaceInstallPolicy,
    check_reserved_agents, is_downgrade, native_abi_major, plan_install, validate_install_catalog,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, Sqlite, Transaction};

const FILE_POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const BUNDLE_REGISTRY_SCHEMA_VERSION: i64 = 4;
const NATIVE_ABI_MAJOR: i64 = 3;

/// Failures from the installed-bundle registry and shared bundle install policy.
#[derive(Clone, thiserror::Error, Debug)]
pub enum BundleRegistryError {
    /// Underlying sqlx/SQLite I/O or query error.
    #[error("sqlite: {0}")]
    Sqlite(#[source] Arc<sqlx::Error>),
    /// Migration runner failure while applying `bundle_migrations/`.
    #[error("migrate: {0}")]
    Migrate(#[source] Arc<sqlx::migrate::MigrateError>),
    /// Prepared-bundle / catalog validation failure from `hya-bundle`.
    #[error("bundle: {0}")]
    Bundle(#[from] hya_bundle::BundleError),
    /// Malformed or inconsistent installed-bundle registry row data.
    #[error("bundle registry data: {0}")]
    BundleRegistryData(String),
    /// Stored prepared catalog bytes for an installed bundle fail re-decode.
    #[error("BUNDLE_REGISTRY_CORRUPT: bundle {bundle_id} stored prepared catalog is corrupt")]
    BundleRegistryCorrupt {
        /// Bundle identity that failed validation.
        bundle_id: String,
    },
    /// Another writer holds the registry lock (`BEGIN IMMEDIATE` busy/locked).
    #[error("BUNDLE_REGISTRY_BUSY: bundle registry writer is busy")]
    BundleRegistryBusy,
    /// Uninstall or lookup named a bundle that is not installed.
    #[error("BUNDLE_NOT_FOUND: bundle {bundle_id} is not installed")]
    BundleNotFound {
        /// Requested bundle id.
        bundle_id: String,
    },
    /// Same version string already installed with a different content digest.
    #[error("BUNDLE_CONTENT_CONFLICT: bundle {bundle_id} version {version} has different content")]
    BundleContentConflict {
        /// Conflicting bundle id.
        bundle_id: String,
        /// Version that already exists with different bytes.
        version: String,
    },
    /// Another installed bundle already owns the incoming namespace.
    #[error(
        "NAMESPACE_CONFLICT: namespace {namespace} is owned by {existing_bundle_id}; \
         incoming bundle {incoming_bundle_id} requires an explicit overwrite"
    )]
    NamespaceConflict {
        /// Contested namespace.
        namespace: String,
        /// Bundle id that currently owns the namespace.
        existing_bundle_id: String,
        /// Bundle id that tried to claim it.
        incoming_bundle_id: String,
    },
    /// The incoming bundle version is lower than the installed one.
    #[error(
        "BUNDLE_DOWNGRADE_REQUIRED: bundle {bundle_id} is installed at {installed_version}; \
         installing {incoming_version} requires an explicit overwrite"
    )]
    BundleDowngradeRequired {
        /// Bundle id.
        bundle_id: String,
        /// Currently installed version.
        installed_version: String,
        /// Lower incoming version.
        incoming_version: String,
    },
    /// An install candidate claims an agent id reserved by a built-in agent.
    #[error(
        "BUNDLE_AGENT_ID_RESERVED: bundle {bundle_id} declares agent {agent_id}, \
         which is a reserved built-in agent id"
    )]
    BundleAgentIdReserved {
        /// Bundle that tried to claim the id.
        bundle_id: String,
        /// Reserved built-in agent id.
        agent_id: String,
    },
}

impl From<sqlx::Error> for BundleRegistryError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sqlite(Arc::new(error))
    }
}

impl From<sqlx::migrate::MigrateError> for BundleRegistryError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        Self::Migrate(Arc::new(error))
    }
}

/// SQLite registry of installed bundles and generation counter.
#[derive(Clone, Debug)]
pub struct BundleRegistry {
    pool: sqlx::SqlitePool,
    native_cache_dir: PathBuf,
}

/// Point-in-time view of generation + all installed rows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleRegistrySnapshot {
    /// Monotonic registry generation after last install/uninstall.
    pub generation: u64,
    /// Readable installed mutable bundles (builtins are passed separately).
    pub bundles: Vec<BundleRegistryRecord>,
    /// Rows whose prepared payload cannot be read by this version.
    pub unreadable: Vec<UnreadableBundleRegistryRecord>,
}

/// Identity and diagnostic for an installed row that cannot be published.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnreadableBundleRegistryRecord {
    /// Bundle identity id, read from registry metadata without decoding the payload.
    pub bundle_id: String,
    /// Installed version string.
    pub version: String,
    /// Installed publisher.
    pub publisher: String,
    /// The payload validation error and reinstall instruction.
    pub error: String,
}

/// One installed bundle row: identity, digests, and prepared catalog bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleRegistryRecord {
    /// Bundle identity id (`publisher/name`).
    pub bundle_id: String,
    /// Installed version string.
    pub version: String,
    /// Publisher field from the prepared bundle.
    pub publisher: String,
    /// Digest of the source package contents.
    pub source_digest: [u8; 32],
    /// Claimed trust tier. Reverify before using it for authorization.
    pub trust_tier: TrustTier,
    /// SHA-256 of the exact archive authenticated by the sidecar, if signed.
    pub archive_sha256: Option<[u8; 32]>,
    /// Detached Sigstore bundle JSON, if supplied at install.
    pub sigstore_bundle_json: Option<String>,
    signed_archive: Option<Vec<u8>>,
    /// Hex digest of `prepared_bytes`.
    pub prepared_digest: String,
    /// Canonical prepared-catalog JSON for this bundle alone.
    pub prepared_bytes: Vec<u8>,
    /// Install timestamp (unix millis).
    pub installed_at: i64,
}

impl BundleRegistryRecord {
    /// Authenticate the stored archive and bind its signed prepared payload to this row.
    #[must_use]
    pub fn verify_stored_trust(
        &self,
        trusted_root: &TrustedRoot,
        policy: &OfficialPolicy,
    ) -> TrustTier {
        if self.trust_tier != TrustTier::Official {
            return self.trust_tier;
        }
        let Ok(verifier) = BundleVerifier::new(trusted_root) else {
            return TrustTier::Local;
        };
        self.verify_stored_trust_with_verifier(&verifier, policy)
    }

    /// Authenticate the stored archive using a pre-constructed [`BundleVerifier`],
    /// without re-preparing the archive from source.
    #[must_use]
    pub fn verify_stored_trust_with_verifier(
        &self,
        verifier: &BundleVerifier,
        policy: &OfficialPolicy,
    ) -> TrustTier {
        if self.trust_tier != TrustTier::Official {
            return self.trust_tier;
        }
        let (Some(archive), Some(digest), Some(signature)) = (
            self.signed_archive.as_deref(),
            self.archive_sha256,
            self.sigstore_bundle_json.as_deref(),
        ) else {
            return TrustTier::Local;
        };
        if archive.len() > hya_bundle::PUBLIC_PACKAGE_MAX_BYTES
            || digest != self.source_digest
            || digest != <[u8; 32]>::from(Sha256::digest(archive))
            || verifier
                .verify_artifact_bundle(digest, signature, policy)
                .is_err()
            || !inspect_public_package_prepared_only(archive)
                .is_ok_and(|prepared| prepared.bytes() == self.prepared_bytes)
        {
            return TrustTier::Local;
        }
        TrustTier::Official
    }
}

/// Load the root used for offline install and registry verification.
pub fn load_bundle_trusted_root() -> Result<TrustedRoot, hya_bundle_trust::TrustError> {
    let cache = hya_store::user_cache_dir().map(|path| path.join("sigstore"));
    hya_bundle_trust::load_trusted_root(cache.as_deref())
}

fn load_bundle_trusted_root_with_digest()
-> Result<(TrustedRoot, [u8; 32]), hya_bundle_trust::TrustError> {
    let cache = hya_store::user_cache_dir().map(|path| path.join("sigstore"));
    hya_bundle_trust::load_trusted_root_with_digest(cache.as_deref())
}

fn bundle_trusted_root_digest() -> Result<[u8; 32], hya_bundle_trust::TrustError> {
    let cache = hya_store::user_cache_dir().map(|path| path.join("sigstore"));
    hya_bundle_trust::trusted_root_digest(cache.as_deref())
}

/// Exact archive bytes and proof verified under the official bundle policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleInstallProvenance {
    archive: Vec<u8>,
    archive_sha256: [u8; 32],
    sigstore_bundle_json: String,
    trust_tier: TrustTier,
    root_digest: [u8; 32],
}

impl BundleInstallProvenance {
    /// Verify a detached proof against the exact archive, using the configured Sigstore root.
    pub fn verify(archive: Vec<u8>, sigstore_bundle_json: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            archive.len() <= hya_bundle::PUBLIC_PACKAGE_MAX_BYTES,
            "signed bundle exceeds the archive size limit"
        );
        let archive_sha256 = Sha256::digest(&archive).into();
        let (root, root_digest) = load_bundle_trusted_root_with_digest()?;
        let verified = verify_artifact_bundle(
            archive_sha256,
            &sigstore_bundle_json,
            &root,
            &OfficialPolicy::hya_official_bundles(),
        )?;
        Ok(Self {
            archive,
            archive_sha256,
            sigstore_bundle_json,
            trust_tier: verified.trust_tier,
            root_digest,
        })
    }

    /// Authenticated archive digest.
    #[must_use]
    pub fn archive_sha256(&self) -> [u8; 32] {
        self.archive_sha256
    }

    /// Tier assigned by the official bundle policy.
    #[must_use]
    pub fn trust_tier(&self) -> TrustTier {
        self.trust_tier
    }
}

/// Point-in-time registry view with validated prepared catalogs.
#[derive(Debug)]
pub struct LoadedBundleRegistrySnapshot {
    /// Monotonic registry generation after last install or uninstall.
    pub generation: u64,
    /// Readable installed bundles and their decoded catalogs.
    pub bundles: Vec<LoadedBundleRegistryRecord>,
    /// Rows whose prepared payload cannot be read by this version.
    pub unreadable: Vec<UnreadableBundleRegistryRecord>,
}

/// A registry row paired with its validated catalog.
#[derive(Debug)]
pub struct LoadedBundleRegistryRecord {
    /// The stored row metadata and bytes.
    pub record: BundleRegistryRecord,
    /// Effective tier after offline re-verification.
    pub trust_tier: TrustTier,
    /// Decoded single-bundle catalog that matches the stored row.
    pub prepared: PreparedCatalog,
}

impl LoadedBundleRegistrySnapshot {
    fn into_public_snapshot(self) -> BundleRegistrySnapshot {
        BundleRegistrySnapshot {
            generation: self.generation,
            unreadable: self.unreadable,
            bundles: self
                .bundles
                .into_iter()
                .map(|loaded| loaded.record)
                .collect(),
        }
    }
}

/// Payload required to install or replace a public package in the registry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleInstallCandidate {
    /// Digest of the source package (identity of content).
    pub source_digest: [u8; 32],
    /// Expected digest of `prepared_bytes` for decode verification.
    pub prepared_digest: String,
    /// Single-bundle prepared catalog encoding.
    pub prepared_bytes: Vec<u8>,
    /// Timestamp written to the row.
    pub installed_at: i64,
}

/// Result of an install attempt after catalog merge validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BundleInstallOutcome {
    /// New `bundle_id` inserted; registry generation advanced.
    Installed {
        /// Generation after insert.
        generation: u64,
    },
    /// Existing id replaced with a new version/content; generation advanced.
    Replaced {
        /// Generation after replace.
        generation: u64,
    },
    /// Same `source_digest` already present; generation unchanged.
    Unchanged {
        /// Current generation.
        generation: u64,
    },
}

/// Successful uninstall advances the registry generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BundleUninstallOutcome {
    /// Bundle row removed; generation advanced.
    Removed {
        /// Generation after removal.
        generation: u64,
    },
}

/// Native replacements validated and written in a transaction before prefix activation.
pub struct StagedNativeAbi {
    transaction: Transaction<'static, Sqlite>,
    rollback: NativeAbiRollback,
}

impl StagedNativeAbi {
    /// Make the replacements visible to the new daemon.
    ///
    /// # Errors
    /// The SQLite commit fails.
    pub async fn commit(self) -> Result<NativeAbiRollback, BundleRegistryError> {
        self.transaction.commit().await?;
        Ok(self.rollback)
    }
}

/// Previous values of the native rows changed by an ABI update.
#[must_use]
pub struct NativeAbiRollback {
    generation: u64,
    previous: Vec<BundleRegistryRecord>,
}

impl NativeAbiRollback {
    /// Restore the prior native rows and publish a new registry generation.
    ///
    /// # Errors
    /// The registry changed since activation or the database cannot be written.
    pub async fn restore(self, registry: &BundleRegistry) -> Result<(), BundleRegistryError> {
        let mut transaction = registry.pool.begin_with("BEGIN IMMEDIATE").await?;
        let generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM bundle_registry_generation WHERE singleton = 1",
        )
        .fetch_one(&mut *transaction)
        .await?;
        if decode_generation(generation)? != self.generation {
            return refuse(
                transaction,
                BundleRegistryError::BundleRegistryData(
                    "installed bundles changed after ABI activation; refusing to overwrite concurrent changes".into(),
                ),
            )
            .await;
        }
        for record in self.previous {
            write_registry_record(&mut transaction, record).await?;
        }
        advance_generation(&mut transaction, self.generation).await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl BundleRegistry {
    /// Open or create the registry database at `path` and run migrations (synchronous=Full).
    /// Connection setup retries transient SQLite locks for up to five seconds;
    /// registry mutations retain their zero busy timeout.
    pub async fn connect(path: &str) -> Result<Self, BundleRegistryError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Self::connect_once(path).await {
                Err(error) if setup_busy(&error) && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    }

    async fn connect_once(path: &str) -> Result<Self, BundleRegistryError> {
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{path}"))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::ZERO);
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .acquire_timeout(FILE_POOL_WAIT_TIMEOUT)
            // Closing the last connection of a WAL database checkpoints under an exclusive lock.
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_with(options)
            .await?;
        if let Err(error) = Self::migrate(&pool).await {
            pool.close().await;
            return Err(error);
        }
        let native_cache_dir = resolve_native_cache_dir(path);
        #[cfg(unix)]
        hya_tool_loader::register_native_cache_dir(native_cache_dir.clone());
        Ok(Self {
            pool,
            native_cache_dir,
        })
    }

    /// Directory where this registry stores pre-extracted content-addressed native
    /// libraries (`<registry_parent>/native`, or [`hya_bundle::default_native_cache_dir`]
    /// for in-memory registries).
    #[must_use]
    pub fn native_cache_dir(&self) -> PathBuf {
        self.native_cache_dir.clone()
    }

    /// Expected pre-extracted path for a native library digest in this registry's
    /// native cache directory.
    #[must_use]
    pub fn native_library_path(&self, library_sha256: &str) -> Option<PathBuf> {
        hya_bundle::native_library_path_in(&self.native_cache_dir, library_sha256)
    }

    /// Read all valid cached ABI v3 `DescribeResponse` protobuf bytes for the
    /// current host (`abi_major = 3`, `host_version = hya_version::VERSION`),
    /// keyed by `prepared_digest`.
    pub async fn cached_native_descriptors(
        &self,
    ) -> Result<BTreeMap<String, Vec<u8>>, BundleRegistryError> {
        let rows = sqlx::query(
            "SELECT d.prepared_digest, d.describe_pb
             FROM bundle_native_descriptor d
             JOIN installed_bundle ib ON ib.bundle_id = d.bundle_id
             WHERE d.prepared_digest = ib.prepared_digest
               AND d.abi_major = ?
               AND d.host_version = ?",
        )
        .bind(NATIVE_ABI_MAJOR)
        .bind(hya_version::VERSION)
        .fetch_all(&self.pool)
        .await?;
        let mut out = BTreeMap::new();
        for row in rows {
            let digest: String = row.try_get("prepared_digest")?;
            let bytes: Vec<u8> = row.try_get("describe_pb")?;
            out.insert(digest, bytes);
        }
        Ok(out)
    }

    /// Read one cached ABI v3 `DescribeResponse` protobuf blob for `(bundle_id, prepared_digest)`
    /// matching the current host (`abi_major = 3`, `host_version = hya_version::VERSION`).
    pub async fn cached_native_descriptor(
        &self,
        bundle_id: &str,
        prepared_digest: &str,
    ) -> Result<Option<Vec<u8>>, BundleRegistryError> {
        let row = sqlx::query(
            "SELECT d.describe_pb
             FROM bundle_native_descriptor d
             JOIN installed_bundle ib ON ib.bundle_id = d.bundle_id
             WHERE d.bundle_id = ?
               AND d.prepared_digest = ?
               AND ib.prepared_digest = ?
               AND d.abi_major = ?
               AND d.host_version = ?",
        )
        .bind(bundle_id)
        .bind(prepared_digest)
        .bind(prepared_digest)
        .bind(NATIVE_ABI_MAJOR)
        .bind(hya_version::VERSION)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(row) => Some(row.try_get("describe_pb")?),
            None => None,
        })
    }

    /// Store a cached ABI v3 `DescribeResponse` protobuf blob for `(bundle_id, prepared_digest)`
    /// under the current host (`abi_major = 3`, `host_version = hya_version::VERSION`).
    ///
    /// Writes only if `installed_bundle` still holds the matching `(bundle_id, prepared_digest)`.
    pub async fn store_native_descriptor(
        &self,
        bundle_id: &str,
        prepared_digest: &str,
        describe_pb: &[u8],
    ) -> Result<(), BundleRegistryError> {
        self.store_native_descriptors(&[(bundle_id, prepared_digest, describe_pb)])
            .await
    }

    /// Store multiple cached ABI v3 `DescribeResponse` protobuf blobs in a single
    /// transaction. Each entry is `(bundle_id, prepared_digest, describe_pb)` and
    /// is written only if `installed_bundle` still matches `(bundle_id, prepared_digest)`.
    pub async fn store_native_descriptors(
        &self,
        entries: &[(&str, &str, &[u8])],
    ) -> Result<(), BundleRegistryError> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut transaction = match self.pool.begin_with("BEGIN IMMEDIATE").await {
            Ok(tx) => tx,
            Err(error) if is_sqlite_busy_or_locked(&error) => {
                return Err(BundleRegistryError::BundleRegistryBusy);
            }
            Err(error) => return Err(BundleRegistryError::from(error)),
        };
        for &(bundle_id, prepared_digest, describe_pb) in entries {
            sqlx::query(
                "INSERT INTO bundle_native_descriptor
                    (bundle_id, prepared_digest, abi_major, host_version, describe_pb)
                 SELECT ib.bundle_id, ib.prepared_digest, ?, ?, ?
                 FROM installed_bundle ib
                 WHERE ib.bundle_id = ? AND ib.prepared_digest = ?
                 ON CONFLICT(bundle_id) DO UPDATE SET
                    prepared_digest = excluded.prepared_digest,
                    abi_major = excluded.abi_major,
                    host_version = excluded.host_version,
                    describe_pb = excluded.describe_pb",
            )
            .bind(NATIVE_ABI_MAJOR)
            .bind(hya_version::VERSION)
            .bind(describe_pb)
            .bind(bundle_id)
            .bind(prepared_digest)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Read the current registry generation singleton.
    pub async fn generation(&self) -> Result<u64, BundleRegistryError> {
        let row =
            sqlx::query("SELECT generation FROM bundle_registry_generation WHERE singleton = 1")
                .fetch_one(&self.pool)
                .await?;
        let generation: i64 = row.try_get("generation")?;
        decode_generation(generation)
    }
    /// Return the ids disabled for every catalog scope.
    pub async fn disabled_bundle_ids(
        &self,
    ) -> Result<std::collections::BTreeSet<String>, BundleRegistryError> {
        let rows = sqlx::query("SELECT bundle_id FROM bundle_disabled ORDER BY bundle_id")
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|row| {
                row.try_get::<String, _>("bundle_id")
                    .map_err(BundleRegistryError::from)
            })
            .collect()
    }

    /// Persist whether a bundle is disabled and advance the watched generation.
    pub async fn set_bundle_enabled(
        &self,
        bundle_id: &str,
        enabled: bool,
    ) -> Result<u64, BundleRegistryError> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current =
            sqlx::query("SELECT generation FROM bundle_registry_generation WHERE singleton = 1")
                .fetch_one(&mut *transaction)
                .await?
                .try_get::<i64, _>("generation")?;
        let changed = if enabled {
            sqlx::query("DELETE FROM bundle_disabled WHERE bundle_id = ?")
                .bind(bundle_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected()
                != 0
        } else {
            sqlx::query("INSERT OR IGNORE INTO bundle_disabled(bundle_id) VALUES (?)")
                .bind(bundle_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected()
                != 0
        };
        let generation = if changed {
            advance_generation(&mut transaction, decode_generation(current)?).await?
        } else {
            decode_generation(current)?
        };
        transaction.commit().await?;
        Ok(generation)
    }

    /// Catalogs of the enabled installed bundles in the registry at `path`;
    /// none when no registry file exists.
    ///
    /// # Errors
    /// The registry cannot be opened or read.
    pub async fn enabled_catalogs(
        path: &std::path::Path,
    ) -> Result<Vec<hya_bundle::PreparedCatalog>, BundleRegistryError> {
        let (catalogs, disabled) = Self::installed_catalogs(path).await?;
        Ok(catalogs
            .into_iter()
            .filter(|catalog| !disabled.contains(&catalog.bundles()[0].identity().id))
            .collect())
    }

    /// Catalogs of every readable installed bundle in the registry at `path`,
    /// enabled or not, and the disabled bundle ids; none when no registry file
    /// exists.
    ///
    /// # Errors
    /// The registry cannot be opened or read.
    pub async fn installed_catalogs(
        path: &std::path::Path,
    ) -> Result<
        (
            Vec<hya_bundle::PreparedCatalog>,
            std::collections::BTreeSet<String>,
        ),
        BundleRegistryError,
    > {
        if !path.is_file() {
            return Ok((Vec::new(), std::collections::BTreeSet::new()));
        }
        let registry = Self::connect(&path.to_string_lossy()).await?;
        let disabled = registry.disabled_bundle_ids().await?;
        let (_, catalogs, _) = registry.verified_catalogs().await?;
        Ok((catalogs, disabled))
    }

    /// Transactional snapshot of generation + all installed bundle rows.
    pub async fn snapshot(&self) -> Result<BundleRegistrySnapshot, BundleRegistryError> {
        Ok(self.snapshot_with_catalogs().await?.into_public_snapshot())
    }

    /// Transactional snapshot with validated catalogs for consumers that need bundle content.
    pub async fn snapshot_with_catalogs(
        &self,
    ) -> Result<LoadedBundleRegistrySnapshot, BundleRegistryError> {
        let mut transaction = self.pool.begin().await?;
        let mut snapshot = Self::snapshot_from_transaction(&mut transaction).await?;
        transaction.commit().await?;
        let official_indices: Vec<usize> = snapshot
            .bundles
            .iter()
            .enumerate()
            .filter_map(|(idx, loaded)| {
                (loaded.record.trust_tier == TrustTier::Official).then_some(idx)
            })
            .collect();
        if !official_indices.is_empty() {
            let policy = OfficialPolicy::hya_official_bundles();
            let verifier = load_bundle_trusted_root()
                .ok()
                .and_then(|root| BundleVerifier::new(&root).ok());
            match verifier {
                None => {
                    for idx in official_indices {
                        snapshot.bundles[idx].trust_tier = TrustTier::Local;
                        snapshot.bundles[idx]
                            .prepared
                            .set_verified_trust(TrustTier::Local);
                    }
                }
                Some(verifier) => {
                    let verified_tiers = tokio::task::spawn_blocking(move || {
                        let results: Vec<TrustTier> = if official_indices.len() == 1 {
                            let idx = official_indices[0];
                            vec![
                                snapshot.bundles[idx]
                                    .record
                                    .verify_stored_trust_with_verifier(&verifier, &policy),
                            ]
                        } else {
                            let workers = official_indices.len().min(parallel_verify_workers());
                            let next = AtomicUsize::new(0);
                            let out: Vec<std::sync::Mutex<Option<TrustTier>>> = (0
                                ..official_indices.len())
                                .map(|_| std::sync::Mutex::new(None))
                                .collect();
                            std::thread::scope(|scope| {
                                for _ in 0..workers {
                                    let next = &next;
                                    let out = &out;
                                    let official_indices = &official_indices;
                                    let bundles = &snapshot.bundles;
                                    let verifier = &verifier;
                                    let policy = &policy;
                                    scope.spawn(move || {
                                        loop {
                                            let slot = next.fetch_add(1, Ordering::Relaxed);
                                            let Some(&bundle_idx) = official_indices.get(slot)
                                            else {
                                                break;
                                            };
                                            let tier = bundles[bundle_idx]
                                                .record
                                                .verify_stored_trust_with_verifier(
                                                    verifier, policy,
                                                );
                                            *out[slot].lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = Some(tier);
                                        }
                                    });
                                }
                            });
                            out.into_iter()
                                .map(|cell| {
                                    cell.into_inner()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .unwrap_or(TrustTier::Local)
                                })
                                .collect()
                        };
                        (snapshot, official_indices, results)
                    })
                    .await
                    .map_err(|error| {
                        BundleRegistryError::BundleRegistryData(format!(
                            "bundle verification worker failed: {error}"
                        ))
                    })?;
                    snapshot = verified_tiers.0;
                    for (idx, tier) in verified_tiers.1.into_iter().zip(verified_tiers.2) {
                        snapshot.bundles[idx].trust_tier = tier;
                        snapshot.bundles[idx].prepared.set_verified_trust(tier);
                    }
                }
            }
        }
        Ok(snapshot)
    }

    /// Validate the candidate against the installed catalog, then insert or
    /// replace under an immediate lock.
    ///
    /// `reserved_agent_ids` are the compiled-in built-in Agent ids. A bundle
    /// that claims any one in its complete Agent closure is rejected here rather
    /// than at catalog publish time, so the operator sees the failure at install.
    pub async fn install(
        &self,
        reserved_agent_ids: &[&str],
        policy: NamespaceInstallPolicy,
        candidate: BundleInstallCandidate,
    ) -> Result<BundleInstallOutcome, BundleRegistryError> {
        self.install_with_provenance(reserved_agent_ids, policy, candidate, None)
            .await
    }

    /// Install a candidate with optional verified provenance for its exact archive.
    ///
    /// Reinstalling the same archive with new provenance updates the existing
    /// row and advances the generation. An unsigned reinstall of identical
    /// content preserves the existing provenance.
    pub async fn install_with_provenance(
        &self,
        reserved_agent_ids: &[&str],
        policy: NamespaceInstallPolicy,
        candidate: BundleInstallCandidate,
        provenance: Option<BundleInstallProvenance>,
    ) -> Result<BundleInstallOutcome, BundleRegistryError> {
        let incoming = decode_candidate(reserved_agent_ids, &candidate)?;
        validate_provenance(&candidate, provenance.as_ref())?;
        let bundle_id = &incoming.identity().id;
        let source_digest = &candidate.source_digest;

        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| {
                if is_sqlite_busy_or_locked(&error) {
                    BundleRegistryError::BundleRegistryBusy
                } else {
                    BundleRegistryError::from(error)
                }
            })?;
        let snapshot = Self::snapshot_from_transaction(&mut transaction).await?;
        let plan = match plan_registry_install(&snapshot, policy, &incoming, source_digest) {
            Ok(plan) => plan,
            Err(refused) => return refuse(transaction, refused).await,
        };

        for loser in &plan.displaced {
            sqlx::query("DELETE FROM installed_bundle WHERE bundle_id = ?")
                .bind(loser)
                .execute(&mut *transaction)
                .await?;
            sqlx::query("DELETE FROM bundle_disabled WHERE bundle_id = ?")
                .bind(loser)
                .execute(&mut *transaction)
                .await?;
        }

        if plan.action == BundleInstallAction::Unchanged {
            let unchanged = provenance.as_ref().is_none_or(|proof| {
                snapshot.bundles.iter().any(|loaded| {
                    let record = &loaded.record;
                    record.bundle_id == *bundle_id
                        && record.trust_tier == proof.trust_tier
                        && record.archive_sha256 == Some(proof.archive_sha256)
                        && record.sigstore_bundle_json.as_ref() == Some(&proof.sigstore_bundle_json)
                        && record.signed_archive.as_ref() == Some(&proof.archive)
                        && record.prepared_bytes == candidate.prepared_bytes
                })
            });
            if unchanged {
                transaction.commit().await?;
                return Ok(BundleInstallOutcome::Unchanged {
                    generation: snapshot.generation,
                });
            }
        }
        let cache_entry = build_fast_cache_entry_for_install(
            &self.native_cache_dir,
            &incoming,
            &candidate,
            provenance.as_ref(),
        )?;
        write_candidate(&mut transaction, incoming.identity(), candidate, provenance).await?;
        if let Some(entry) = cache_entry {
            write_fast_cache_entry(&mut transaction, &entry).await?;
        }
        let generation = advance_generation(&mut transaction, snapshot.generation).await?;
        transaction.commit().await?;
        Ok(if plan.action == BundleInstallAction::Install {
            BundleInstallOutcome::Installed { generation }
        } else {
            BundleInstallOutcome::Replaced { generation }
        })
    }

    /// Validate and stage native replacements without publishing them.
    ///
    /// The caller verifies and downloads all replacements first. Only existing
    /// native IDs can be replaced. Enablement and unrelated rows are preserved.
    ///
    /// # Errors
    /// The registry changed during staging, an archive or resulting catalog is invalid,
    /// or the transaction fails.
    pub async fn stage_native_for_abi(
        &self,
        expected_generation: u64,
        reserved_agent_ids: &[&str],
        replacements: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
    ) -> Result<StagedNativeAbi, BundleRegistryError> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let snapshot = Self::snapshot_from_transaction(&mut transaction).await?;
        if snapshot.generation != expected_generation {
            return refuse(
                transaction,
                BundleRegistryError::BundleRegistryData(
                    "installed bundles changed during update; retry hya update".into(),
                ),
            )
            .await;
        }
        let mut catalog: std::collections::BTreeMap<_, _> = snapshot
            .bundles
            .iter()
            .map(|loaded| {
                (
                    loaded.record.bundle_id.clone(),
                    loaded.prepared.bundles()[0].clone(),
                )
            })
            .collect();
        let mut records: std::collections::BTreeMap<_, _> = snapshot
            .bundles
            .into_iter()
            .map(|loaded| (loaded.record.bundle_id.clone(), loaded.record))
            .collect();
        let mut staged = Vec::new();
        let mut previous = Vec::new();
        for (candidate, provenance) in replacements {
            validate_provenance(&candidate, provenance.as_ref())?;
            let incoming = decode_candidate(reserved_agent_ids, &candidate)?;
            let identity = incoming.identity();
            let old = catalog.get(&identity.id);
            let valid = is_native(&incoming)
                && old.is_some_and(|old| {
                    is_native(old)
                        && old.identity().publisher == identity.publisher
                        && !is_downgrade(&identity.version, &old.identity().version)
                });
            let Some(record) = records.remove(&identity.id).filter(|record| {
                valid
                    && (record.trust_tier != TrustTier::Official
                        || provenance
                            .as_ref()
                            .is_some_and(|proof| proof.trust_tier() == TrustTier::Official))
            }) else {
                return refuse(
                    transaction,
                    BundleRegistryError::BundleRegistryData(format!(
                        "invalid native ABI replacement for {}",
                        identity.id
                    )),
                )
                .await;
            };
            previous.push(record);
            catalog.insert(identity.id.clone(), incoming.clone());
            staged.push((incoming, candidate, provenance));
        }
        validate_install_catalog(catalog.values(), None, &[], None)?;
        for (incoming, candidate, provenance) in staged {
            let cache_entry = build_fast_cache_entry_for_install(
                &self.native_cache_dir,
                &incoming,
                &candidate,
                provenance.as_ref(),
            )?;
            write_candidate(&mut transaction, incoming.identity(), candidate, provenance).await?;
            if let Some(entry) = cache_entry {
                write_fast_cache_entry(&mut transaction, &entry).await?;
            }
        }
        let generation = advance_generation(&mut transaction, snapshot.generation).await?;
        Ok(StagedNativeAbi {
            transaction,
            rollback: NativeAbiRollback {
                generation,
                previous,
            },
        })
    }

    /// Report what [`Self::install`] would do with `candidate` under `policy`,
    /// running the same validation (reserved Agent ids, downgrade, namespace,
    /// content, and merged-catalog checks) against a read snapshot. Nothing is
    /// written and the generation never moves; a concurrent writer can still
    /// change the outcome before a later install.
    pub async fn plan_install(
        &self,
        reserved_agent_ids: &[&str],
        policy: NamespaceInstallPolicy,
        candidate: &BundleInstallCandidate,
    ) -> Result<BundleInstallPlan, BundleRegistryError> {
        let incoming = decode_candidate(reserved_agent_ids, candidate)?;
        let mut transaction = self.pool.begin().await?;
        let snapshot = Self::snapshot_from_transaction(&mut transaction).await?;
        transaction.commit().await?;
        plan_registry_install(&snapshot, policy, &incoming, &candidate.source_digest)
    }

    /// Remove an installed bundle after re-validating the remaining catalog.
    pub async fn uninstall(
        &self,
        bundle_id: &str,
    ) -> Result<BundleUninstallOutcome, BundleRegistryError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| {
                if is_sqlite_busy_or_locked(&error) {
                    BundleRegistryError::BundleRegistryBusy
                } else {
                    BundleRegistryError::from(error)
                }
            })?;
        let snapshot = Self::snapshot_from_transaction(&mut transaction).await?;
        if !snapshot
            .bundles
            .iter()
            .any(|loaded| loaded.record.bundle_id == bundle_id)
            && !snapshot
                .unreadable
                .iter()
                .any(|row| row.bundle_id == bundle_id)
        {
            let missing = BundleRegistryError::BundleNotFound {
                bundle_id: bundle_id.to_string(),
            };
            return refuse(transaction, missing).await;
        }

        let mut complete = Vec::new();
        for loaded in &snapshot.bundles {
            if loaded.record.bundle_id == bundle_id {
                continue;
            }
            complete.push(loaded.prepared.bundles()[0].clone());
        }
        if !complete.is_empty()
            && let Err(invalid) = BundleCatalog::from_prepared(&complete)
        {
            return refuse(transaction, invalid.into()).await;
        }

        let deleted = sqlx::query("DELETE FROM installed_bundle WHERE bundle_id = ?")
            .bind(bundle_id)
            .execute(&mut *transaction)
            .await?;
        if deleted.rows_affected() != 1 {
            return Err(BundleRegistryError::BundleRegistryData(
                "bundle registry uninstall row is missing".to_string(),
            ));
        }
        sqlx::query("DELETE FROM bundle_disabled WHERE bundle_id = ?")
            .bind(bundle_id)
            .execute(&mut *transaction)
            .await?;
        let generation = advance_generation(&mut transaction, snapshot.generation).await?;
        transaction.commit().await?;
        Ok(BundleUninstallOutcome::Removed { generation })
    }

    async fn snapshot_from_transaction(
        transaction: &mut Transaction<'_, Sqlite>,
    ) -> Result<LoadedBundleRegistrySnapshot, BundleRegistryError> {
        let generation = Self::generation_in(transaction).await?;
        let rows = sqlx::query(INSTALLED_ROWS)
            .fetch_all(&mut **transaction)
            .await?;
        let mut bundles = Vec::with_capacity(rows.len());
        let mut unreadable = Vec::new();
        for row in rows {
            let record = record_from_row(&row)?;
            match decode_record(&record) {
                Ok(prepared) => bundles.push(LoadedBundleRegistryRecord {
                    trust_tier: if record.trust_tier == TrustTier::Official {
                        TrustTier::Local
                    } else {
                        record.trust_tier
                    },
                    record,
                    prepared,
                }),
                Err(error) => unreadable.push(unreadable_record(record, &error)),
            }
        }
        Ok(LoadedBundleRegistrySnapshot {
            generation,
            bundles,
            unreadable,
        })
    }

    /// Generation and readable catalogs for runtime publication, with official
    /// rows re-verified.
    ///
    /// Reads lightweight verified metadata from `bundle_fast_cache` without
    /// traversing multi-megabyte `prepared_bytes` or `signed_archive` blobs in
    /// `installed_bundle`. Any missing, invalidated, root/policy-changed, or
    /// native-artifact-changed rows fall back to full parallel verification and
    /// lazily backfill `bundle_fast_cache` and `<native_cache_dir>/<sha256>.<ext>`.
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
        let mut transaction = self.pool.begin().await?;
        let generation = Self::generation_in(&mut transaction).await?;
        let policy = OfficialPolicy::hya_official_bundles();
        let policy_digest = policy.digest();
        let current_root_digest = bundle_trusted_root_digest().ok();
        let rows = sqlx::query(FAST_CATALOG_ROWS)
            .fetch_all(&mut *transaction)
            .await?;

        enum SlotResult {
            Catalog(PreparedCatalog),
            Missed(String),
        }

        let mut slots = Vec::with_capacity(rows.len());
        let mut missed_indices = Vec::new();
        for (idx, row) in rows.into_iter().enumerate() {
            let bundle_id: String = row.try_get("bundle_id")?;
            if let Some(catalog) = try_decode_fast_catalog_row(
                &row,
                &bundle_id,
                &self.native_cache_dir,
                &policy_digest,
                current_root_digest.as_ref(),
            )? {
                slots.push(SlotResult::Catalog(catalog));
            } else {
                missed_indices.push((idx, bundle_id.clone()));
                slots.push(SlotResult::Missed(bundle_id));
            }
        }

        let mut missed_records = Vec::with_capacity(missed_indices.len());
        for (_, bundle_id) in &missed_indices {
            if let Some(row) = sqlx::query(INSTALLED_ROW_BY_ID)
                .bind(bundle_id)
                .fetch_optional(&mut *transaction)
                .await?
            {
                missed_records.push(record_from_row(&row)?);
            }
        }
        transaction.commit().await?;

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

        let verified =
            verify_records_parallel(missed_records, self.native_cache_dir.clone(), policy).await?;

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

    /// Lightweight CLI metadata for all readable installed bundles.
    ///
    /// Reads only compact CLI/prerequisite cache columns from `bundle_fast_cache`
    /// without decoding full manifests or touching multi-megabyte BLOBs. Missing
    /// or invalidated rows fall back to parallel verification and backfill the cache.
    pub(crate) async fn verified_cli_entries(
        &self,
    ) -> Result<Vec<BundleCliCacheEntry>, BundleRegistryError> {
        let mut transaction = self.pool.begin().await?;
        let policy = OfficialPolicy::hya_official_bundles();
        let policy_digest = policy.digest();
        let current_root_digest = bundle_trusted_root_digest().ok();
        let rows = sqlx::query(FAST_CLI_ROWS)
            .fetch_all(&mut *transaction)
            .await?;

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
                .fetch_optional(&mut *transaction)
                .await?
            {
                missed_records.push(record_from_row(&row)?);
            }
        }
        transaction.commit().await?;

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

        let verified =
            verify_records_parallel(missed_records, self.native_cache_dir.clone(), policy).await?;
        let mut backfill = Vec::new();
        let mut by_id = BTreeMap::new();
        for item in verified {
            if let VerifiedRowOutcome::Readable {
                bundle_id,
                catalog,
                cache_entry,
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
        let mut transaction = match self.pool.begin_with("BEGIN IMMEDIATE").await {
            Ok(tx) => tx,
            Err(error) => {
                tracing::debug!(error = %error, "skipping bundle fast-cache backfill");
                return;
            }
        };
        for entry in entries {
            if let Err(error) = write_fast_cache_entry_guarded(&mut transaction, entry).await {
                tracing::debug!(
                    bundle_id = %entry.bundle_id,
                    error = %error,
                    "skipping bundle fast-cache entry backfill"
                );
                let _ = transaction.rollback().await;
                return;
            }
        }
        if let Err(error) = transaction.commit().await {
            tracing::debug!(error = %error, "skipping bundle fast-cache backfill commit");
        }
    }

    async fn generation_in(
        transaction: &mut Transaction<'_, Sqlite>,
    ) -> Result<u64, BundleRegistryError> {
        let row =
            sqlx::query("SELECT generation FROM bundle_registry_generation WHERE singleton = 1")
                .fetch_one(&mut **transaction)
                .await?;
        decode_generation(row.try_get("generation")?)
    }

    async fn migrate(pool: &sqlx::SqlitePool) -> Result<(), BundleRegistryError> {
        let current_version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(pool)
            .await?;
        if current_version == BUNDLE_REGISTRY_SCHEMA_VERSION {
            return Ok(());
        }
        // SQLite's sqlx migration lock is a no-op. Reserve the writer before
        // reading migration history so concurrent openers cannot apply the
        // same version from stale history. Individual migrations use savepoints.
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        let current_version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *transaction)
            .await?;
        if current_version == BUNDLE_REGISTRY_SCHEMA_VERSION {
            transaction.commit().await?;
            return Ok(());
        }
        sqlx::migrate!("./bundle_migrations")
            .run_direct(&mut *transaction)
            .await?;
        sqlx::query(&format!(
            "PRAGMA user_version = {BUNDLE_REGISTRY_SCHEMA_VERSION}"
        ))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }
}

/// Compact CLI and prerequisite metadata for one readable installed bundle.
#[derive(Clone, Debug)]
pub(crate) struct BundleCliCacheEntry {
    pub(crate) bundle_id: String,
    pub(crate) overrides: Option<String>,
    pub(crate) requires: Vec<String>,
    pub(crate) cli: Vec<CliCommand>,
}

const INSTALLED_ROWS: &str = "SELECT bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at,
        trust_tier, archive_sha256, sigstore_bundle_json, signed_archive
 FROM installed_bundle ORDER BY bundle_id COLLATE BINARY";

const INSTALLED_ROW_BY_ID: &str = "SELECT bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at,
        trust_tier, archive_sha256, sigstore_bundle_json, signed_archive
 FROM installed_bundle WHERE bundle_id = ?";

const FAST_CATALOG_ROWS: &str = "SELECT ib.bundle_id,
        ib.version,
        ib.publisher,
        ib.source_digest,
        ib.prepared_digest,
        length(ib.prepared_bytes) AS prepared_len,
        length(ib.signed_archive) AS archive_len,
        c.version AS cache_version,
        c.publisher AS cache_publisher,
        c.source_digest AS cache_source_digest,
        c.prepared_digest AS cache_prepared_digest,
        c.prepared_len AS cache_prepared_len,
        c.archive_len AS cache_archive_len,
        c.claimed_trust_tier AS cache_claimed_trust_tier,
        c.verified_trust_tier AS cache_verified_trust_tier,
        c.policy_digest AS cache_policy_digest,
        c.root_digest AS cache_root_digest,
        c.format_version AS cache_format_version,
        c.manifest_bytes AS cache_manifest_bytes,
        c.native_sha256 AS cache_native_sha256,
        c.native_size AS cache_native_size,
        c.native_mtime_secs AS cache_native_mtime_secs,
        c.native_mtime_nanos AS cache_native_mtime_nanos,
        c.native_ino AS cache_native_ino
 FROM installed_bundle ib
 LEFT JOIN bundle_fast_cache c ON c.bundle_id = ib.bundle_id
 ORDER BY ib.bundle_id COLLATE BINARY";

const FAST_CLI_ROWS: &str = "SELECT ib.bundle_id,
        ib.version,
        ib.publisher,
        ib.source_digest,
        ib.prepared_digest,
        length(ib.prepared_bytes) AS prepared_len,
        length(ib.signed_archive) AS archive_len,
        c.version AS cache_version,
        c.publisher AS cache_publisher,
        c.source_digest AS cache_source_digest,
        c.prepared_digest AS cache_prepared_digest,
        c.prepared_len AS cache_prepared_len,
        c.archive_len AS cache_archive_len,
        c.claimed_trust_tier AS cache_claimed_trust_tier,
        c.verified_trust_tier AS cache_verified_trust_tier,
        c.policy_digest AS cache_policy_digest,
        c.root_digest AS cache_root_digest,
        c.format_version AS cache_format_version,
        c.cli_json AS cache_cli_json,
        c.requires_json AS cache_requires_json,
        c.overrides AS cache_overrides
 FROM installed_bundle ib
 LEFT JOIN bundle_fast_cache c ON c.bundle_id = ib.bundle_id
 ORDER BY ib.bundle_id COLLATE BINARY";

fn record_from_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<BundleRegistryRecord, BundleRegistryError> {
    let bundle_id: String = row.try_get("bundle_id")?;
    let source_digest: Vec<u8> = row.try_get("source_digest")?;
    let source_digest: [u8; 32] = source_digest.try_into().map_err(|digest: Vec<u8>| {
        BundleRegistryError::BundleRegistryData(format!(
            "bundle `{bundle_id}` source digest has {} bytes, expected 32",
            digest.len()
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
            .and_then(|bytes| bytes.try_into().ok()),
        sigstore_bundle_json: row.try_get("sigstore_bundle_json")?,
        signed_archive: row.try_get("signed_archive")?,
        version: row.try_get("version")?,
        publisher: row.try_get("publisher")?,
        prepared_digest: row.try_get("prepared_digest")?,
        prepared_bytes: row.try_get("prepared_bytes")?,
        installed_at: row.try_get("installed_at")?,
        bundle_id,
        source_digest,
    })
}

/// Decode a row's catalog and check that it matches the row metadata.
fn decode_record(record: &BundleRegistryRecord) -> Result<PreparedCatalog, String> {
    let prepared = PreparedCatalog::decode(&record.prepared_bytes, &record.prepared_digest)
        .map_err(|error| error.to_string())?;
    let [bundle] = prepared.bundles() else {
        return Err("prepared catalog must contain exactly one bundle".to_string());
    };
    let identity = bundle.identity();
    if identity.id != record.bundle_id
        || identity.version != record.version
        || identity.publisher != record.publisher
    {
        return Err("registry metadata does not match the prepared catalog".to_string());
    }
    Ok(prepared)
}

fn unreadable_record(record: BundleRegistryRecord, error: &str) -> UnreadableBundleRegistryRecord {
    UnreadableBundleRegistryRecord {
        bundle_id: record.bundle_id,
        version: record.version,
        publisher: record.publisher,
        error: format!("{error}; please reinstall the bundle with `hya bundle install`"),
    }
}

/// Stable spelling used for a trust tier in the registry and CLI.
#[must_use]
pub const fn trust_tier_label(tier: TrustTier) -> &'static str {
    match tier {
        TrustTier::Official => "official",
        TrustTier::Verified => "verified",
        TrustTier::Local => "local",
    }
}

fn is_native(bundle: &Bundle) -> bool {
    bundle
        .runtime()
        .is_some_and(|runtime| runtime.kind == hya_bundle::PreparedRuntimeKind::Native)
}

fn validate_provenance(
    candidate: &BundleInstallCandidate,
    provenance: Option<&BundleInstallProvenance>,
) -> Result<(), BundleRegistryError> {
    if let Some(proof) = provenance
        && (proof.archive_sha256 != candidate.source_digest
            || inspect_public_package(&proof.archive)?.bytes() != candidate.prepared_bytes)
    {
        return Err(BundleRegistryError::BundleRegistryData(
            "signed archive does not match the install candidate".to_string(),
        ));
    }
    Ok(())
}

async fn write_candidate(
    transaction: &mut Transaction<'_, Sqlite>,
    identity: &hya_proto::bundle::BundleIdentity,
    candidate: BundleInstallCandidate,
    provenance: Option<BundleInstallProvenance>,
) -> Result<(), BundleRegistryError> {
    let BundleInstallCandidate {
        source_digest,
        prepared_digest,
        prepared_bytes,
        installed_at,
    } = candidate;
    let (archive_sha256, sigstore_bundle_json, signed_archive, trust_tier) = match provenance {
        Some(proof) => (
            Some(proof.archive_sha256),
            Some(proof.sigstore_bundle_json),
            Some(proof.archive),
            proof.trust_tier,
        ),
        None => (None, None, None, TrustTier::Local),
    };
    write_registry_record(
        transaction,
        BundleRegistryRecord {
            bundle_id: identity.id.clone(),
            version: identity.version.clone(),
            publisher: identity.publisher.clone(),
            source_digest,
            prepared_digest,
            prepared_bytes,
            installed_at,
            trust_tier,
            archive_sha256,
            sigstore_bundle_json,
            signed_archive,
        },
    )
    .await
}

async fn write_registry_record(
    transaction: &mut Transaction<'_, Sqlite>,
    record: BundleRegistryRecord,
) -> Result<(), BundleRegistryError> {
    sqlx::query(
            "INSERT INTO installed_bundle
             (bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes,
              installed_at, trust_tier, archive_sha256, sigstore_bundle_json, signed_archive)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(bundle_id) DO UPDATE SET
                version = excluded.version, publisher = excluded.publisher,
                source_digest = excluded.source_digest, prepared_digest = excluded.prepared_digest,
                prepared_bytes = excluded.prepared_bytes, installed_at = excluded.installed_at,
                trust_tier = excluded.trust_tier, archive_sha256 = excluded.archive_sha256,
                sigstore_bundle_json = excluded.sigstore_bundle_json, signed_archive = excluded.signed_archive",
        )
        .bind(record.bundle_id)
        .bind(record.version)
        .bind(record.publisher)
        .bind(record.source_digest.to_vec())
        .bind(record.prepared_digest)
        .bind(record.prepared_bytes)
        .bind(record.installed_at)
        .bind(trust_tier_label(record.trust_tier))
        .bind(record.archive_sha256.map(|sha| sha.to_vec()))
        .bind(record.sigstore_bundle_json)
        .bind(record.signed_archive)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// Decode an install candidate into its single bundle and reject any Agent id
/// that collides with a compiled-in built-in.
fn decode_candidate(
    reserved_agent_ids: &[&str],
    candidate: &BundleInstallCandidate,
) -> Result<Bundle, BundleRegistryError> {
    let prepared = PreparedCatalog::decode(&candidate.prepared_bytes, &candidate.prepared_digest)?;
    let [incoming] = prepared.bundles() else {
        return Err(BundleRegistryError::BundleRegistryData(
            "install candidate must contain exactly one mutable installed bundle".to_string(),
        ));
    };
    check_reserved_agents(incoming, reserved_agent_ids)?;
    Ok(incoming.clone())
}

fn plan_registry_install(
    snapshot: &LoadedBundleRegistrySnapshot,
    policy: NamespaceInstallPolicy,
    incoming: &Bundle,
    source_digest: &[u8; 32],
) -> Result<BundleInstallPlan, BundleRegistryError> {
    let installed = snapshot
        .bundles
        .iter()
        .map(|loaded| (&loaded.prepared.bundles()[0], &loaded.record.source_digest));
    let mut plan = plan_install(
        installed,
        incoming,
        source_digest,
        policy,
        InstallScope::User,
    )?;
    // An unreadable row has no validated version to compare; replacing it repairs that id.
    if plan.action == BundleInstallAction::Install
        && let Some(row) = snapshot
            .unreadable
            .iter()
            .find(|row| row.bundle_id == incoming.identity().id)
    {
        plan.action = BundleInstallAction::Replace {
            installed_version: row.version.clone(),
        };
    }
    Ok(plan)
}

fn decode_generation(generation: i64) -> Result<u64, BundleRegistryError> {
    u64::try_from(generation).map_err(|_| {
        BundleRegistryError::BundleRegistryData(format!(
            "invalid bundle registry generation `{generation}`"
        ))
    })
}

async fn advance_generation(
    transaction: &mut Transaction<'_, Sqlite>,
    current_generation: u64,
) -> Result<u64, BundleRegistryError> {
    let generation = current_generation.checked_add(1).ok_or_else(|| {
        BundleRegistryError::BundleRegistryData("bundle registry generation overflow".to_string())
    })?;
    let stored_generation = i64::try_from(generation).map_err(|_| {
        BundleRegistryError::BundleRegistryData(
            "bundle registry generation exceeds SQLite range".to_string(),
        )
    })?;
    let updated =
        sqlx::query("UPDATE bundle_registry_generation SET generation = ? WHERE singleton = 1")
            .bind(stored_generation)
            .execute(&mut **transaction)
            .await?;
    if updated.rows_affected() != 1 {
        return Err(BundleRegistryError::BundleRegistryData(
            "bundle registry generation row is missing".to_string(),
        ));
    }
    Ok(generation)
}

/// End a write transaction that refused its change: roll it back now and
/// return `refused`. A dropped transaction rolls back only when its pooled
/// connection is returned later, and keeps the `BEGIN IMMEDIATE` write lock
/// until then; with `busy_timeout(0)` a retry right after the refusal (for
/// example `install --overwrite`) would fail as `BundleRegistryBusy`.
async fn refuse<T>(
    transaction: Transaction<'_, Sqlite>,
    refused: BundleRegistryError,
) -> Result<T, BundleRegistryError> {
    transaction.rollback().await?;
    Err(refused)
}

fn setup_busy(error: &BundleRegistryError) -> bool {
    match error {
        BundleRegistryError::Sqlite(error) => is_sqlite_busy_or_locked(error),
        BundleRegistryError::Migrate(error) => match error.as_ref() {
            sqlx::migrate::MigrateError::Execute(error)
            | sqlx::migrate::MigrateError::ExecuteMigration(error, _) => {
                is_sqlite_busy_or_locked(error)
            }
            _ => false,
        },
        _ => false,
    }
}

fn is_sqlite_busy_or_locked(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(database_error) = error else {
        return false;
    };
    database_error
        .code()
        .and_then(|code| code.parse::<u32>().ok())
        .is_some_and(|code| matches!(code & 0xff, 5 | 6))
}

fn resolve_native_cache_dir(path: &str) -> PathBuf {
    if path == ":memory:" || path.starts_with(":memory:") || path.starts_with("file::memory:") {
        return hya_bundle::default_native_cache_dir();
    }
    Path::new(path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join("native"))
        .unwrap_or_else(hya_bundle::default_native_cache_dir)
}

fn parallel_verify_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 6)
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
        cache_entry: Option<Box<FastCacheEntry>>,
    },
    Unreadable(UnreadableBundleRegistryRecord),
}

fn parse_trust_tier_label(label: &str) -> Option<TrustTier> {
    match label {
        "official" => Some(TrustTier::Official),
        "verified" => Some(TrustTier::Verified),
        "local" => Some(TrustTier::Local),
        _ => None,
    }
}

fn validate_fast_cache_common(
    row: &sqlx::sqlite::SqliteRow,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<TrustTier>, BundleRegistryError> {
    let Some(cache_format_version) = row.try_get::<Option<i64>, _>("cache_format_version")? else {
        return Ok(None);
    };
    if cache_format_version != i64::from(hya_bundle::validation::PREPARED_FORMAT_VERSION) {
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
    }

    Ok(Some(verified_tier))
}

fn try_decode_fast_catalog_row(
    row: &sqlx::sqlite::SqliteRow,
    bundle_id: &str,
    native_cache_dir: &Path,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<PreparedCatalog>, BundleRegistryError> {
    let Some(verified_tier) = validate_fast_cache_common(row, policy_digest, current_root_digest)?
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

fn try_decode_fast_cli_row(
    row: &sqlx::sqlite::SqliteRow,
    bundle_id: &str,
    policy_digest: &[u8; 32],
    current_root_digest: Option<&[u8; 32]>,
) -> Result<Option<BundleCliCacheEntry>, BundleRegistryError> {
    if validate_fast_cache_common(row, policy_digest, current_root_digest)?.is_none() {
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
    policy: OfficialPolicy,
) -> Result<Vec<VerifiedRowOutcome>, BundleRegistryError> {
    tokio::task::spawn_blocking(move || {
        let needs_root = records
            .iter()
            .any(|record| record.trust_tier == TrustTier::Official);
        let root_bundle = if needs_root {
            load_bundle_trusted_root_with_digest()
                .ok()
                .and_then(|(root, digest)| {
                    BundleVerifier::new(&root)
                        .ok()
                        .map(|verifier| (verifier, digest))
                })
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
                                record.verify_stored_trust_with_verifier(verifier, &policy)
                            })
                    } else {
                        record.trust_tier
                    };
                    prepared.set_verified_trust(verified_tier);

                    let root_digest = root_bundle.as_ref().map(|(_, digest)| *digest);
                    let cache_entry = build_fast_cache_entry_from_record(
                        &native_cache_dir,
                        record,
                        &prepared.bundles()[0],
                        verified_tier,
                        policy_digest,
                        root_digest,
                    )
                    .map(Box::new);
                    let lightweight = prepared.without_native_library_payload();
                    VerifiedRowOutcome::Readable {
                        bundle_id: record.bundle_id.clone(),
                        catalog: lightweight,
                        cache_entry,
                    }
                }
                Err(error) => VerifiedRowOutcome::Unreadable(unreadable_record_ref(record, &error)),
            }
        };

        if records.len() <= 1 {
            return records.iter().map(verify_one).collect();
        }

        let workers = records.len().min(parallel_verify_workers());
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
    .map_err(|error| {
        BundleRegistryError::BundleRegistryData(format!(
            "bundle verification worker failed: {error}"
        ))
    })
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

fn build_fast_cache_entry_for_install(
    native_cache_dir: &Path,
    bundle: &Bundle,
    candidate: &BundleInstallCandidate,
    provenance: Option<&BundleInstallProvenance>,
) -> Result<Option<FastCacheEntry>, BundleRegistryError> {
    let policy_digest = OfficialPolicy::hya_official_bundles().digest();
    let (claimed_tier, verified_tier, archive_len, archive_sha256, sigstore_sha256, root_digest) =
        match provenance {
            Some(proof) => (
                proof.trust_tier,
                proof.trust_tier,
                i64::try_from(proof.archive.len()).ok(),
                Some(proof.archive_sha256),
                Some(Sha256::digest(proof.sigstore_bundle_json.as_bytes()).into()),
                Some(proof.root_digest),
            ),
            None => (TrustTier::Local, TrustTier::Local, None, None, None, None),
        };
    let Ok(prepared_len) = i64::try_from(candidate.prepared_bytes.len()) else {
        return Ok(None);
    };
    let native = match extract_native_library(native_cache_dir, bundle) {
        Ok(meta) => meta,
        Err(error) => {
            tracing::warn!(
                bundle_id = %bundle.identity().id,
                error = %error,
                "failed to pre-extract native library at install; will retry on load"
            );
            return Ok(None);
        }
    };
    let stripped = hya_bundle::without_native_library_payload(bundle);
    let Ok(manifest_bytes) = serde_json::to_vec(&stripped) else {
        return Ok(None);
    };
    let Ok(cli_json) = serde_json::to_vec(bundle.cli()) else {
        return Ok(None);
    };
    let Ok(requires_json) = serde_json::to_vec(bundle.requires()) else {
        return Ok(None);
    };
    Ok(Some(FastCacheEntry {
        bundle_id: bundle.identity().id.clone(),
        version: bundle.identity().version.clone(),
        publisher: bundle.identity().publisher.clone(),
        source_digest: candidate.source_digest,
        prepared_digest: candidate.prepared_digest.clone(),
        prepared_len,
        archive_len,
        claimed_trust_tier: claimed_tier,
        verified_trust_tier: verified_tier,
        archive_sha256,
        sigstore_sha256,
        policy_digest: (claimed_tier == TrustTier::Official).then_some(policy_digest),
        root_digest: (claimed_tier == TrustTier::Official)
            .then_some(root_digest)
            .flatten(),
        format_version: i64::from(bundle.format_version),
        manifest_bytes,
        cli_json,
        requires_json,
        overrides: bundle.overrides().map(ToOwned::to_owned),
        native,
    }))
}

fn build_fast_cache_entry_from_record(
    native_cache_dir: &Path,
    record: &BundleRegistryRecord,
    bundle: &Bundle,
    verified_tier: TrustTier,
    policy_digest: [u8; 32],
    root_digest: Option<[u8; 32]>,
) -> Option<FastCacheEntry> {
    if record.trust_tier == TrustTier::Official && root_digest.is_none() {
        return None;
    }
    let prepared_len = i64::try_from(record.prepared_bytes.len()).ok()?;
    let archive_len = match &record.signed_archive {
        Some(archive) => Some(i64::try_from(archive.len()).ok()?),
        None => None,
    };
    let native = match extract_native_library(native_cache_dir, bundle) {
        Ok(meta) => meta,
        Err(error) => {
            tracing::warn!(
                bundle_id = %record.bundle_id,
                error = %error,
                "failed to extract native library during fast-cache backfill"
            );
            return None;
        }
    };
    let stripped = hya_bundle::without_native_library_payload(bundle);
    let manifest_bytes = serde_json::to_vec(&stripped).ok()?;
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
    transaction: &mut Transaction<'_, Sqlite>,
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
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn write_fast_cache_entry_guarded(
    transaction: &mut Transaction<'_, Sqlite>,
    entry: &FastCacheEntry,
) -> Result<(), BundleRegistryError> {
    // Only backfill if `installed_bundle` still holds the exact row we verified.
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
    .fetch_optional(&mut **transaction)
    .await?;
    if matches.is_some() {
        write_fast_cache_entry(transaction, entry).await?;
    }
    Ok(())
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    unsafe { libc::geteuid() }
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
    let Some(path) = hya_bundle::native_library_path_in(cache_dir, &expected.sha256) else {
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

fn sha256_file_hex(path: &Path) -> Result<String, String> {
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
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn ensure_private_native_dir(cache_dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        if !cache_dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(cache_dir)
                .map_err(|error| {
                    format!(
                        "create native library cache dir {}: {error}",
                        cache_dir.display()
                    )
                })?;
        }
        let meta = std::fs::symlink_metadata(cache_dir).map_err(|error| {
            format!(
                "stat native library cache dir {}: {error}",
                cache_dir.display()
            )
        })?;
        if !meta.file_type().is_dir() {
            return Err(format!(
                "native library cache path {} is not a directory",
                cache_dir.display()
            ));
        }
        if (meta.permissions().mode() & 0o077) != 0 {
            std::fs::set_permissions(cache_dir, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    format!(
                        "chmod native library cache dir {}: {error}",
                        cache_dir.display()
                    )
                },
            )?;
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(cache_dir).map_err(|error| {
            format!(
                "create native library cache dir {}: {error}",
                cache_dir.display()
            )
        })?;
    }
    Ok(())
}

fn extract_native_library(
    cache_dir: &Path,
    bundle: &Bundle,
) -> Result<Option<ExtractedNativeMeta>, String> {
    let Some((library_path, expected_sha)) = hya_bundle::native_library_identity(bundle) else {
        return Ok(None);
    };
    let Some(dest_path) = hya_bundle::native_library_path_in(cache_dir, expected_sha) else {
        return Err(format!(
            "bundle `{}` has invalid native library sha256 `{expected_sha}`",
            bundle.identity().id
        ));
    };
    let expected_lower = expected_sha.to_ascii_lowercase();
    ensure_private_native_dir(cache_dir)?;

    // Preserve an existing valid content-addressed file in place so already-dlopen'd
    // processes keep their inode intact.
    if let Ok(existing_meta) = read_extracted_meta(&dest_path, &expected_lower)
        && sha256_file_hex(&dest_path).is_ok_and(|actual| actual == expected_lower)
    {
        return Ok(Some(existing_meta));
    }

    let resource = bundle
        .extensions()
        .iter()
        .find(|resource| resource.source_path == library_path && resource.binary_base64.is_some())
        .ok_or_else(|| {
            format!(
                "bundle `{}` carries no embedded native library at `{library_path}`",
                bundle.identity().id
            )
        })?;
    let bytes = resource
        .source_bytes()
        .map_err(|error| format!("decode native library `{library_path}`: {error}"))?;
    let actual_sha = hya_bundle::validation::digest_bytes(&bytes);
    if !actual_sha.eq_ignore_ascii_case(&expected_lower) {
        return Err(format!(
            "native library `{library_path}` digest mismatch: expected {expected_lower}, got {actual_sha}"
        ));
    }

    let mut temp = tempfile::Builder::new()
        .prefix(".native-")
        .tempfile_in(cache_dir)
        .map_err(|error| {
            format!(
                "create temporary native library in {}: {error}",
                cache_dir.display()
            )
        })?;
    {
        use std::io::Write as _;
        temp.write_all(&bytes)
            .map_err(|error| format!("write native library {}: {error}", dest_path.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("chmod native library {}: {error}", dest_path.display()))?;
    }
    temp.persist(&dest_path).map_err(|error| {
        format!(
            "persist native library {}: {}",
            dest_path.display(),
            error.error
        )
    })?;
    read_extracted_meta(&dest_path, &expected_lower).map(Some)
}

#[cfg(test)]
mod disabled_tests {
    use super::*;

    #[tokio::test]
    async fn replacement_preserves_disabled_and_removal_clears_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = std::env::temp_dir().join(format!(
            "hya-registry-disabled-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let registry = BundleRegistry::connect(&path.to_string_lossy()).await?;
        for (id, version, digest) in [
            ("test/original", "1.0.0", 1),
            ("test/original", "2.0.0", 2),
            ("test/original", "1.0.0", 4),
            ("test/replacement", "1.0.0", 3),
        ] {
            let prepared = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
                id,
                vec![hya_bundle::SourceFile::new(
                    "bundle.yaml",
                    format!(
                        "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: {version}, publisher: test }}\nnamespace: shared\n"
                    ),
                )],
            ))?;
            registry
                .install(
                    &[],
                    if id == "test/replacement" {
                        NamespaceInstallPolicy::OverwriteConflicts
                    } else {
                        NamespaceInstallPolicy::DenyConflicts
                    },
                    BundleInstallCandidate {
                        source_digest: [digest; 32],
                        prepared_digest: prepared.digest().to_string(),
                        prepared_bytes: prepared.bytes().to_vec(),
                        installed_at: 1,
                    },
                )
                .await?;
            if version == "2.0.0" || digest == 4 {
                assert!(registry.disabled_bundle_ids().await?.contains(id));
            }
            if version == "2.0.0" {
                sqlx::query("UPDATE installed_bundle SET prepared_bytes = ? WHERE bundle_id = ?")
                    .bind(vec![0_u8])
                    .bind(id)
                    .execute(&registry.pool)
                    .await?;
                assert_eq!(registry.snapshot().await?.unreadable.len(), 1);
            }
            if id == "test/replacement" {
                assert!(
                    !registry
                        .disabled_bundle_ids()
                        .await?
                        .contains("test/original")
                );
            }
            registry.set_bundle_enabled(id, false).await?;
        }
        registry.uninstall("test/replacement").await?;
        assert!(registry.disabled_bundle_ids().await?.is_empty());
        registry.pool.close().await;
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn bundle_registry_pool_disables_lifetime_and_idle_retirement()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "hya-registry-pool-opts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("registry.sqlite3");
        let registry = BundleRegistry::connect(&path.to_string_lossy()).await?;
        assert_eq!(
            registry.pool.options().get_acquire_timeout(),
            FILE_POOL_WAIT_TIMEOUT
        );
        assert_eq!(registry.pool.options().get_max_lifetime(), None);
        assert_eq!(registry.pool.options().get_idle_timeout(), None);
        registry.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod fastpath_tests {
    use super::*;

    fn temp_registry_dir(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "hya-registry-fastpath-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("registry.sqlite3");
        (dir, db)
    }

    fn native_cli_candidate(
        id: &str,
        version: &str,
        lib_bytes: &[u8],
        source_digest: [u8; 32],
    ) -> (PreparedCatalog, BundleInstallCandidate) {
        let prepared = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            id,
            vec![
                hya_bundle::SourceFile::new(
                    "bundle.yaml",
                    format!(
                        "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: {version}, publisher: test }}\nruntime:\n  kind: native\n  abi_version: 3\n  library: native/libdemo.so\n  capabilities: [apis]\ncli:\n  - name: demo-fast\n    about: Fast CLI entry.\n    api: status\n"
                    ),
                ),
                hya_bundle::SourceFile::new("native/libdemo.so", lib_bytes),
            ],
        ))
        .expect("prepare native cli bundle");
        let candidate = BundleInstallCandidate {
            source_digest,
            prepared_digest: prepared.digest().to_owned(),
            prepared_bytes: prepared.bytes().to_vec(),
            installed_at: 1,
        };
        (prepared, candidate)
    }

    #[tokio::test]
    async fn install_extracts_native_so_populates_cache_and_lazy_backfills_after_clear()
    -> Result<(), Box<dyn std::error::Error>> {
        let (dir, db_path) = temp_registry_dir("backfill");
        let registry = BundleRegistry::connect(&db_path.to_string_lossy()).await?;

        let user_version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&registry.pool)
            .await?;
        assert_eq!(user_version, BUNDLE_REGISTRY_SCHEMA_VERSION);

        let lib_bytes = b"\x7fELF-fastpath-native-fixture-bytes";
        let lib_sha = hya_bundle::validation::digest_bytes(lib_bytes);
        let (prepared, candidate) =
            native_cli_candidate("test/native", "1.0.0", lib_bytes, [1; 32]);
        registry
            .install(&[], NamespaceInstallPolicy::DenyConflicts, candidate)
            .await?;

        // Install immediately populated `bundle_fast_cache` and extracted `<sha256>.<ext>`.
        let cached_count: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&registry.pool)
            .await?;
        assert_eq!(cached_count, 1);
        let extracted = registry.native_library_path(&lib_sha).unwrap();
        assert_eq!(std::fs::read(&extracted)?, lib_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::symlink_metadata(&extracted)?.permissions().mode() & 0o777,
                0o600
            );
        }

        // Warm fast-path read returns manifest-only `PreparedCatalog` (no base64 `.so`) with full digest.
        let (gen1, catalogs, unreadable) = registry.verified_catalogs().await?;
        assert_eq!(gen1, 1);
        assert!(unreadable.is_empty());
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].digest(), prepared.digest());
        assert!(catalogs[0].bytes().is_empty());
        assert!(
            catalogs[0].bundles()[0].extensions()[0]
                .binary_base64
                .is_none()
        );
        assert_eq!(
            hya_bundle::native_library_identity(&catalogs[0].bundles()[0]),
            Some(("native/libdemo.so", lib_sha.as_str()))
        );

        // Warm CLI cache returns exact CLI entries without reading blobs.
        let cli_entries = registry.verified_cli_entries().await?;
        assert_eq!(cli_entries.len(), 1);
        assert_eq!(cli_entries[0].bundle_id, "test/native");
        assert_eq!(cli_entries[0].cli.len(), 1);
        assert_eq!(cli_entries[0].cli[0].name, "demo-fast");

        // Simulate a pre-0004 DB upgrade: clear cache table and delete extracted `.so`.
        sqlx::query("DELETE FROM bundle_fast_cache")
            .execute(&registry.pool)
            .await?;
        std::fs::remove_file(&extracted)?;
        assert!(!extracted.exists());

        // First `verified_catalogs()` lazily backfills both cache and extracted `.so`.
        let (_, backfilled, unreadable) = registry.verified_catalogs().await?;
        assert!(unreadable.is_empty());
        assert_eq!(backfilled.len(), 1);
        assert_eq!(backfilled[0].digest(), prepared.digest());
        assert_eq!(std::fs::read(&extracted)?, lib_bytes);
        let cached_after: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&registry.pool)
            .await?;
        assert_eq!(cached_after, 1);

        // Tampering with extracted `.so` on disk invalidates fast check and re-extracts original bytes.
        std::fs::write(&extracted, b"tampered-native-bytes")?;
        let (_, recovered, unreadable) = registry.verified_catalogs().await?;
        assert!(unreadable.is_empty());
        assert_eq!(recovered.len(), 1);
        assert_eq!(std::fs::read(&extracted)?, lib_bytes);

        registry.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[tokio::test]
    async fn sql_tamper_triggers_invalidate_cache_and_native_descriptors()
    -> Result<(), Box<dyn std::error::Error>> {
        let (dir, db_path) = temp_registry_dir("tamper");
        let registry = BundleRegistry::connect(&db_path.to_string_lossy()).await?;
        let (prepared, candidate) =
            native_cli_candidate("test/tamper", "1.0.0", b"\x7fELF-tamper", [2; 32]);
        registry
            .install(&[], NamespaceInstallPolicy::DenyConflicts, candidate)
            .await?;

        // Store native descriptor and verify roundtrip + batch read.
        registry
            .store_native_descriptor("test/tamper", prepared.digest(), b"describe-pb-v3")
            .await?;
        assert_eq!(
            registry
                .cached_native_descriptor("test/tamper", prepared.digest())
                .await?,
            Some(b"describe-pb-v3".to_vec())
        );
        let all_desc = registry.cached_native_descriptors().await?;
        assert_eq!(
            all_desc.get(prepared.digest()).map(Vec::as_slice),
            Some(&b"describe-pb-v3"[..])
        );
        // Stale digest write is ignored.
        registry
            .store_native_descriptor("test/tamper", "wrong-digest", b"stale")
            .await?;
        assert_eq!(
            registry
                .cached_native_descriptor("test/tamper", prepared.digest())
                .await?,
            Some(b"describe-pb-v3".to_vec())
        );

        // 1. Direct SQL trust_tier escalation triggers cache deletion and demotes to Local.
        sqlx::query("UPDATE installed_bundle SET trust_tier = 'official' WHERE bundle_id = ?")
            .bind("test/tamper")
            .execute(&registry.pool)
            .await?;
        let cache_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_fast_cache")
            .fetch_one(&registry.pool)
            .await?;
        let desc_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM bundle_native_descriptor")
            .fetch_one(&registry.pool)
            .await?;
        assert_eq!(cache_rows, 0);
        assert_eq!(desc_rows, 0);
        let (_, catalogs, unreadable) = registry.verified_catalogs().await?;
        assert!(unreadable.is_empty());
        assert_eq!(catalogs.len(), 1);
        let bundle_catalog = BundleCatalog::from_verified_catalogs(&[&catalogs[0]])?;
        assert!(!bundle_catalog.is_official("test/tamper"));

        // 2. Direct SQL prepared_bytes corruption triggers cache deletion and reports unreadable.
        sqlx::query("UPDATE installed_bundle SET prepared_bytes = ? WHERE bundle_id = ?")
            .bind(vec![0_u8])
            .bind("test/tamper")
            .execute(&registry.pool)
            .await?;
        let (_, catalogs, unreadable) = registry.verified_catalogs().await?;
        assert!(catalogs.is_empty());
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].bundle_id, "test/tamper");
        assert!(
            unreadable[0].error.contains("digest")
                && unreadable[0].error.contains("please reinstall")
        );

        registry.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
