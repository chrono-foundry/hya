//! Durable installed-bundle registry (separate SQLite DB from the session store).

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bundle_trust::{OfficialPolicy, TrustedRoot, verify_artifact_bundle};
use hya_bundle::TrustTier;
use hya_bundle::{Bundle, BundleCatalog, PreparedCatalog, inspect_public_package};
use sha2::{Digest, Sha256};

pub use crate::app::bundle_install::BundleInstallAction;
pub use crate::app::bundle_install::BundleInstallPlan;
pub(crate) use crate::app::bundle_install::InstallScope;
pub use crate::app::bundle_install::NamespaceInstallPolicy;
pub(crate) use crate::app::bundle_install::check_reserved_agents;
pub(crate) use crate::app::bundle_install::is_downgrade;
pub(crate) use crate::app::bundle_install::native_abi_major;
pub(crate) use crate::app::bundle_install::plan_install;
pub(crate) use crate::app::bundle_install::validate_install_catalog;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, Sqlite, Transaction};

const FILE_POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

const BUNDLE_MIGRATIONS: hya_store::EmbeddedMigrations = &[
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
];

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
    pub(crate) fn verify_stored_trust(
        &self,
        trusted_root: &TrustedRoot,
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
            || verify_artifact_bundle(digest, signature, trusted_root, policy).is_err()
            || !inspect_public_package(archive)
                .is_ok_and(|prepared| prepared.bytes() == self.prepared_bytes)
        {
            return TrustTier::Local;
        }
        TrustTier::Official
    }
}

/// Load the root used for offline install and registry verification.
pub(crate) fn load_bundle_trusted_root() -> Result<TrustedRoot, crate::bundle_trust::TrustError> {
    let cache = hya_store::user_cache_dir().map(|path| path.join("sigstore"));
    crate::bundle_trust::load_trusted_root(cache.as_deref())
}

/// Exact archive bytes and proof verified under the official bundle policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BundleInstallProvenance {
    archive: Vec<u8>,
    archive_sha256: [u8; 32],
    sigstore_bundle_json: String,
    trust_tier: TrustTier,
}

impl BundleInstallProvenance {
    /// Verify a detached proof against the exact archive, using the configured Sigstore root.
    pub(crate) fn verify(archive: Vec<u8>, sigstore_bundle_json: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            archive.len() <= hya_bundle::PUBLIC_PACKAGE_MAX_BYTES,
            "signed bundle exceeds the archive size limit"
        );
        let archive_sha256 = Sha256::digest(&archive).into();
        let root = load_bundle_trusted_root()?;
        verify_artifact_bundle(
            archive_sha256,
            &sigstore_bundle_json,
            &root,
            &OfficialPolicy::hya_official_bundles(),
        )?;
        Ok(Self {
            archive,
            archive_sha256,
            sigstore_bundle_json,
            trust_tier: TrustTier::Official,
        })
    }

    /// Authenticated archive digest.
    #[must_use]
    pub(crate) fn archive_sha256(&self) -> [u8; 32] {
        self.archive_sha256
    }

    /// Tier assigned by the official bundle policy.
    #[must_use]
    pub(crate) fn trust_tier(&self) -> TrustTier {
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
pub(crate) struct StagedNativeAbi {
    transaction: Transaction<'static, Sqlite>,
    rollback: NativeAbiRollback,
}

impl StagedNativeAbi {
    /// Make the replacements visible to the new daemon.
    ///
    /// # Errors
    /// The SQLite commit fails.
    pub(crate) async fn commit(self) -> Result<NativeAbiRollback, BundleRegistryError> {
        self.transaction.commit().await?;
        Ok(self.rollback)
    }
}

/// Previous values of the native rows changed by an ABI update.
#[must_use]
pub(crate) struct NativeAbiRollback {
    generation: u64,
    previous: Vec<BundleRegistryRecord>,
}

impl NativeAbiRollback {
    /// Restore the prior native rows and publish a new registry generation.
    ///
    /// # Errors
    /// The registry changed since activation or the database cannot be written.
    pub(crate) async fn restore(
        self,
        registry: &BundleRegistry,
    ) -> Result<(), BundleRegistryError> {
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
        Ok(Self { pool })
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
    pub(crate) async fn enabled_catalogs(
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
    pub(crate) async fn installed_catalogs(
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
        let catalogs = registry
            .snapshot_with_catalogs()
            .await?
            .bundles
            .into_iter()
            .map(|loaded| loaded.prepared)
            .collect();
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
        if snapshot
            .bundles
            .iter()
            .any(|loaded| loaded.record.trust_tier == TrustTier::Official)
        {
            let root = load_bundle_trusted_root();
            let policy = OfficialPolicy::hya_official_bundles();
            for loaded in &mut snapshot.bundles {
                if loaded.record.trust_tier == TrustTier::Official {
                    loaded.trust_tier = root.as_ref().map_or(TrustTier::Local, |root| {
                        loaded.record.verify_stored_trust(root, &policy)
                    });
                    loaded.prepared.set_verified_trust(loaded.trust_tier);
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
    pub(crate) async fn install_with_provenance(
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
        write_candidate(&mut transaction, incoming.identity(), candidate, provenance).await?;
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
    pub(crate) async fn stage_native_for_abi(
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
            write_candidate(&mut transaction, incoming.identity(), candidate, provenance).await?;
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
    /// Unlike [`Self::snapshot_with_catalogs`], each row is decoded and
    /// verified as it is read and its stored payloads are then dropped, so
    /// memory peaks near one signed archive instead of the whole registry.
    /// The catalogs keep no canonical bytes; the rows still hold them.
    pub(crate) async fn verified_catalogs(
        &self,
    ) -> Result<
        (
            u64,
            Vec<PreparedCatalog>,
            Vec<UnreadableBundleRegistryRecord>,
        ),
        BundleRegistryError,
    > {
        use futures::TryStreamExt as _;
        let mut transaction = self.pool.begin().await?;
        let generation = Self::generation_in(&mut transaction).await?;
        let policy = OfficialPolicy::hya_official_bundles();
        let mut root = None;
        let mut catalogs = Vec::new();
        let mut unreadable = Vec::new();
        let mut rows = sqlx::query(INSTALLED_ROWS).fetch(&mut *transaction);
        while let Some(row) = rows.try_next().await? {
            let record = record_from_row(&row)?;
            drop(row);
            match decode_record(&record) {
                Ok(mut prepared) => {
                    if record.trust_tier == TrustTier::Official {
                        let root = root.get_or_insert_with(load_bundle_trusted_root);
                        prepared.set_verified_trust(
                            root.as_ref().map_or(TrustTier::Local, |root| {
                                record.verify_stored_trust(root, &policy)
                            }),
                        );
                    }
                    prepared.discard_bytes();
                    catalogs.push(prepared);
                }
                Err(error) => unreadable.push(unreadable_record(record, &error)),
            }
        }
        drop(rows);
        transaction.commit().await?;
        Ok((generation, catalogs, unreadable))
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
        // SQLite's sqlx migration lock is a no-op. Reserve the writer before
        // reading migration history so concurrent openers cannot apply the
        // same version from stale history. Individual migrations use savepoints.
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        hya_store::embedded_migrator(BUNDLE_MIGRATIONS)
            .await?
            .run_direct(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

const INSTALLED_ROWS: &str = "SELECT bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at,
        trust_tier, archive_sha256, sigstore_bundle_json, signed_archive
 FROM installed_bundle ORDER BY bundle_id COLLATE BINARY";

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
pub(crate) const fn trust_tier_label(tier: TrustTier) -> &'static str {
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
    identity: &hya_native_v3_wire::domain::bundle::BundleIdentity,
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
            let prepared = hya_bundle::prepare::prepare_package(hya_bundle::BundleSource::new(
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
