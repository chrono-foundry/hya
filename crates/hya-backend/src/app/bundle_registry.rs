//! Durable installed-bundle registry (separate SQLite DB from the session store).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bundle::{
    Bundle, BundleCatalog, CliCommand, PreparedCatalog, PreparedRuntimeKind, TrustTier,
    inspect_public_package, inspect_public_package_prepared_only,
};
use crate::bundle_trust::{BundleVerifier, OfficialPolicy, TrustedRoot, verify_artifact_bundle};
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

reg_structs! {
    #[derive(Clone, Eq, PartialEq)] pub struct BundleInstallPlan { pub action: BundleInstallAction, pub displaced: Vec<String> }
    #[derive(Clone)] pub struct BundleRegistry { pool: sqlx::SqlitePool, native_cache_dir: PathBuf }
    #[derive(Clone, Eq, PartialEq)] pub struct BundleRegistrySnapshot { pub generation: u64, pub bundles: Vec<BundleRegistryRecord>, pub unreadable: Vec<UnreadableBundleRegistryRecord> }
    #[derive(Clone, Eq, PartialEq)] pub struct UnreadableBundleRegistryRecord { pub bundle_id: String, pub version: String, pub publisher: String, pub error: String }
    #[derive(Clone, Eq, PartialEq)] pub struct BundleRegistryRecord {
        pub bundle_id: String, pub version: String, pub publisher: String, pub source_digest: [u8; 32],
        pub trust_tier: TrustTier, pub archive_sha256: Option<[u8; 32]>, pub sigstore_bundle_json: Option<String>,
        signed_archive: Option<Vec<u8>>, pub prepared_digest: String, pub prepared_bytes: Vec<u8>, pub installed_at: i64,
    }
    #[derive(Clone, Eq, PartialEq)] pub(crate) struct BundleInstallProvenance { archive: Vec<u8>, archive_sha256: [u8; 32], sigstore_bundle_json: String, trust_tier: TrustTier }
    pub struct LoadedBundleRegistrySnapshot { pub generation: u64, pub bundles: Vec<LoadedBundleRegistryRecord>, pub unreadable: Vec<UnreadableBundleRegistryRecord> }
    pub struct LoadedBundleRegistryRecord { pub record: BundleRegistryRecord, pub trust_tier: TrustTier, pub prepared: PreparedCatalog }
    #[derive(Clone, Eq, PartialEq)] pub struct BundleInstallCandidate { pub source_digest: [u8; 32], pub prepared_digest: String, pub prepared_bytes: Vec<u8>, pub installed_at: i64 }
    #[derive(Clone)] pub(crate) struct BundleCliCacheEntry { pub(crate) bundle_id: String, pub(crate) overrides: Option<String>, pub(crate) requires: Vec<String>, pub(crate) cli: Vec<CliCommand> }
}
pub(crate) struct StagedNativeAbi {
    transaction: Transaction<'static, Sqlite>,
    rollback: NativeAbiRollback,
}
#[must_use]
pub(crate) struct NativeAbiRollback {
    generation: u64,
    previous: Vec<BundleRegistryRecord>,
}
pub(crate) const fn trust_tier_label(t: TrustTier) -> &'static str {
    match t {
        TrustTier::Official => "official",
        TrustTier::Verified => "verified",
        TrustTier::Local => "local",
    }
}

impl BundleRegistryRecord {
    pub(crate) fn verify_stored_trust(&self, v: &BundleVerifier, p: &OfficialPolicy) -> TrustTier {
        if self.trust_tier != TrustTier::Official {
            return self.trust_tier;
        }
        let (Some(arch), Some(dig), Some(sig)) = (
            self.signed_archive.as_deref(),
            self.archive_sha256,
            self.sigstore_bundle_json.as_deref(),
        ) else {
            return TrustTier::Local;
        };
        if arch.len() <= crate::bundle::PUBLIC_PACKAGE_MAX_BYTES
            && dig == self.source_digest
            && dig == <[u8; 32]>::from(Sha256::digest(arch))
            && v.verify_artifact_bundle(dig, sig, p).is_ok()
            && inspect_public_package_prepared_only(arch)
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
        anyhow::ensure!(
            archive.len() <= crate::bundle::PUBLIC_PACKAGE_MAX_BYTES,
            "signed bundle exceeds the archive size limit"
        );
        let sha: [u8; 32] = Sha256::digest(&archive).into();
        verify_artifact_bundle(
            sha,
            &sig,
            &load_bundle_trusted_root()?,
            &OfficialPolicy::hya_official_bundles(),
        )?;
        Ok(Self {
            archive,
            archive_sha256: sha,
            sigstore_bundle_json: sig,
            trust_tier: TrustTier::Official,
        })
    }
    pub(crate) fn archive_sha256(&self) -> [u8; 32] {
        self.archive_sha256
    }
    pub(crate) fn trust_tier(&self) -> TrustTier {
        self.trust_tier
    }
}

impl StagedNativeAbi {
    pub(crate) async fn commit(self) -> Result<NativeAbiRollback, BundleRegistryError> {
        self.transaction.commit().await?;
        Ok(self.rollback)
    }
}
impl NativeAbiRollback {
    pub(crate) async fn restore(self, reg: &BundleRegistry) -> Result<(), BundleRegistryError> {
        let mut tx = reg.pool.begin_with("BEGIN IMMEDIATE").await?;
        if BundleRegistry::generation_in(&mut tx).await? != self.generation {
            return refuse(tx, data_err("installed bundles changed after ABI activation; refusing to overwrite concurrent changes")).await;
        }
        for r in self.previous {
            write_registry_record(&mut tx, r).await?;
        }
        advance_generation(&mut tx, self.generation).await?;
        tx.commit().await?;
        Ok(())
    }
}

impl BundleRegistry {
    pub fn native_cache_dir(&self) -> PathBuf {
        self.native_cache_dir.clone()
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
            .synchronous(SqliteSynchronous::Full)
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
        #[cfg(unix)]
        crate::tool_loader::register_native_cache_dir(native_cache_dir.clone());
        Ok(Self {
            pool,
            native_cache_dir,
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
        Ok(g)
    }
    pub async fn snapshot(&self) -> Result<BundleRegistrySnapshot, BundleRegistryError> {
        let l = self.snapshot_with_catalogs().await?;
        Ok(BundleRegistrySnapshot {
            generation: l.generation,
            unreadable: l.unreadable,
            bundles: l.bundles.into_iter().map(|b| b.record).collect(),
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
                load_bundle_trusted_root()
                    .ok()
                    .and_then(|r| BundleVerifier::new(&r).ok()),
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
                    snap = tokio::task::spawn_blocking(move || {
                        for i in off {
                            let t = snap.bundles[i].record.verify_stored_trust(&v, &pol);
                            snap.bundles[i].trust_tier = t;
                            snap.bundles[i].prepared.set_verified_trust(t);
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
        let incoming = decode_candidate(resv, &cand)?;
        validate_provenance(&cand, prov.as_ref())?;
        let bid = &incoming.identity().id;
        let mut tx = begin_immediate(&self.pool).await?;
        let snap = Self::snapshot_from_transaction(&mut tx).await?;
        let plan = match plan_registry_install(&snap, pol, &incoming, &cand.source_digest) {
            Ok(p) => p,
            Err(e) => return refuse(tx, e).await,
        };
        for loser in &plan.displaced {
            delete_bundle_rows(&mut tx, loser).await?;
        }
        if plan.action == BundleInstallAction::Unchanged
            && prov.as_ref().is_none_or(|p| {
                snap.bundles.iter().any(|l| {
                    let r = &l.record;
                    r.bundle_id == *bid
                        && r.trust_tier == p.trust_tier
                        && r.archive_sha256 == Some(p.archive_sha256)
                        && r.sigstore_bundle_json.as_ref() == Some(&p.sigstore_bundle_json)
                        && r.signed_archive.as_ref() == Some(&p.archive)
                        && r.prepared_bytes == cand.prepared_bytes
                })
            })
        {
            tx.commit().await?;
            return Ok(BundleInstallOutcome::Unchanged {
                generation: snap.generation,
            });
        }
        let _ = extract_native_library(&self.native_cache_dir, &incoming);
        write_candidate(&mut tx, incoming.identity(), cand, prov).await?;
        let generation = advance_generation(&mut tx, snap.generation).await?;
        tx.commit().await?;
        Ok(if plan.action == BundleInstallAction::Install {
            BundleInstallOutcome::Installed { generation }
        } else {
            BundleInstallOutcome::Replaced { generation }
        })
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
        for (inc, cand, prov) in staged {
            let _ = extract_native_library(&self.native_cache_dir, &inc);
            write_candidate(&mut tx, inc.identity(), cand, prov).await?;
        }
        let generation = advance_generation(&mut tx, snap.generation).await?;
        Ok(StagedNativeAbi {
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
        let inc = decode_candidate(resv, cand)?;
        let mut tx = self.pool.begin().await?;
        let snap = Self::snapshot_from_transaction(&mut tx).await?;
        tx.commit().await?;
        plan_registry_install(&snap, pol, &inc, &cand.source_digest)
    }
    pub async fn uninstall(&self, id: &str) -> Result<BundleUninstallOutcome, BundleRegistryError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let snap = Self::snapshot_from_transaction(&mut tx).await?;
        if !snap.bundles.iter().any(|l| l.record.bundle_id == id)
            && !snap.unreadable.iter().any(|r| r.bundle_id == id)
        {
            return refuse(
                tx,
                BundleRegistryError::BundleNotFound {
                    bundle_id: id.into(),
                },
            )
            .await;
        }
        let rem: Vec<_> = snap
            .bundles
            .iter()
            .filter(|l| l.record.bundle_id != id)
            .map(|l| l.prepared.bundles()[0].clone())
            .collect();
        if !rem.is_empty()
            && let Err(e) = BundleCatalog::from_prepared(&rem)
        {
            return refuse(tx, e.into()).await;
        }
        if delete_bundle_rows(&mut tx, id).await? != 1 {
            return Err(data_err("bundle registry uninstall row is missing"));
        }
        let generation = advance_generation(&mut tx, snap.generation).await?;
        tx.commit().await?;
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
        let snap = self.snapshot_with_catalogs().await?;
        let (cache_dir, generation, unreadable) = (
            self.native_cache_dir.clone(),
            snap.generation,
            snap.unreadable,
        );
        let cats = tokio::task::spawn_blocking(move || {
            snap.bundles
                .into_iter()
                .map(|l| {
                    if extract_native_library(&cache_dir, &l.prepared.bundles()[0]).is_ok() {
                        l.prepared.without_native_library_payload()
                    } else {
                        l.prepared
                    }
                })
                .collect()
        })
        .await
        .map_err(|e| data_err(format!("bundle extract worker failed: {e}")))?;
        Ok((generation, cats, unreadable))
    }
    pub(crate) async fn verified_cli_entries(
        &self,
    ) -> Result<Vec<BundleCliCacheEntry>, BundleRegistryError> {
        Ok(self
            .verified_catalogs()
            .await?
            .1
            .into_iter()
            .map(|c| {
                let b = &c.bundles()[0];
                BundleCliCacheEntry {
                    bundle_id: b.identity().id.clone(),
                    overrides: b.overrides().map(ToOwned::to_owned),
                    requires: b.requires().to_vec(),
                    cli: b.cli().to_vec(),
                }
            })
            .collect())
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
                Err(e) => unreadable.push(UnreadableBundleRegistryRecord {
                    bundle_id: r.bundle_id,
                    version: r.version,
                    publisher: r.publisher,
                    error: format!("{e}; please reinstall the bundle with `hya bundle install`"),
                }),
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
pub(crate) fn load_bundle_trusted_root() -> Result<TrustedRoot, crate::bundle_trust::TrustError> {
    crate::bundle_trust::load_trusted_root(
        crate::store::user_cache_dir()
            .map(|p| p.join("sigstore"))
            .as_deref(),
    )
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
pub(crate) fn plan_install<'a, D: PartialEq + ?Sized + 'a>(
    inst: impl Iterator<Item = (&'a Bundle, &'a D)> + Clone,
    inc: &Bundle,
    dig: &D,
    pol: NamespaceInstallPolicy,
    scope: InstallScope,
) -> Result<BundleInstallPlan, BundleRegistryError> {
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
        .clone()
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
    if scope == InstallScope::User {
        let rep = !same && iv.is_some_and(|old| old != ver || abi_up);
        validate_install_catalog(
            inst.map(|(b, _)| b),
            rep.then_some(bid.as_str()),
            &displaced,
            (ex.is_none() || rep || !displaced.is_empty()).then_some(inc),
        )?;
    }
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
    Ok(BundleInstallPlan { action, displaced })
}
fn record_from_row(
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
    if let Some(p) = p
        && (p.archive_sha256 != c.source_digest
            || inspect_public_package(&p.archive)?.bytes() != c.prepared_bytes)
    {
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
fn plan_registry_install(
    snap: &LoadedBundleRegistrySnapshot,
    pol: NamespaceInstallPolicy,
    inc: &Bundle,
    dig: &[u8; 32],
) -> Result<BundleInstallPlan, BundleRegistryError> {
    let mut plan = plan_install(
        snap.bundles
            .iter()
            .map(|l| (&l.prepared.bundles()[0], &l.record.source_digest)),
        inc,
        dig,
        pol,
        InstallScope::User,
    )?;
    if plan.action == BundleInstallAction::Install
        && let Some(row) = snap
            .unreadable
            .iter()
            .find(|r| r.bundle_id == inc.identity().id)
    {
        plan.action = BundleInstallAction::Replace {
            installed_version: row.version.clone(),
        };
    }
    Ok(plan)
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
fn resolve_native_cache_dir(path: &str) -> PathBuf {
    if path == ":memory:" || path.starts_with(":memory:") || path.starts_with("file::memory:") {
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
fn extract_native_library(cache_dir: &Path, bundle: &Bundle) -> Result<(), String> {
    let Some((lp, sha)) = crate::bundle::native_library_identity(bundle) else {
        return Ok(());
    };
    let dest = crate::bundle::native_library_path_in(cache_dir, sha)
        .ok_or_else(|| format!("invalid native library sha256 `{sha}`"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        if !cache_dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(cache_dir)
                .map_err(|e| e.to_string())?;
        }
        if (std::fs::symlink_metadata(cache_dir)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o077)
            != 0
        {
            let _ = std::fs::set_permissions(cache_dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(cache_dir).map_err(|e| e.to_string())?;
    if dest.is_file()
        && std::fs::read(&dest)
            .is_ok_and(|b| crate::bundle::validation::digest_bytes(&b).eq_ignore_ascii_case(sha))
    {
        return Ok(());
    }
    let res = bundle
        .extensions()
        .iter()
        .find(|r| r.source_path == lp && r.binary_base64.is_some())
        .ok_or_else(|| format!("missing embedded native library `{lp}`"))?;
    let bytes = res.source_bytes().map_err(|e| e.to_string())?;
    if !crate::bundle::validation::digest_bytes(&bytes).eq_ignore_ascii_case(sha) {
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
    Ok(())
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
async fn write_candidate(
    tx: &mut Transaction<'_, Sqlite>,
    id: &hya_native_v3_wire::domain::bundle::BundleIdentity,
    c: BundleInstallCandidate,
    prov: Option<BundleInstallProvenance>,
) -> Result<(), BundleRegistryError> {
    let (archive_sha256, sigstore_bundle_json, signed_archive, trust_tier) = match prov {
        Some(p) => (
            Some(p.archive_sha256),
            Some(p.sigstore_bundle_json),
            Some(p.archive),
            p.trust_tier,
        ),
        None => (None, None, None, TrustTier::Local),
    };
    write_registry_record(
        tx,
        BundleRegistryRecord {
            bundle_id: id.id.clone(),
            version: id.version.clone(),
            publisher: id.publisher.clone(),
            source_digest: c.source_digest,
            prepared_digest: c.prepared_digest,
            prepared_bytes: c.prepared_bytes,
            installed_at: c.installed_at,
            trust_tier,
            archive_sha256,
            sigstore_bundle_json,
            signed_archive,
        },
    )
    .await
}
async fn write_registry_record(
    tx: &mut Transaction<'_, Sqlite>,
    r: BundleRegistryRecord,
) -> Result<(), BundleRegistryError> {
    sqlx::query("INSERT INTO installed_bundle (bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at, trust_tier, archive_sha256, sigstore_bundle_json, signed_archive) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(bundle_id) DO UPDATE SET version = excluded.version, publisher = excluded.publisher, source_digest = excluded.source_digest, prepared_digest = excluded.prepared_digest, prepared_bytes = excluded.prepared_bytes, installed_at = excluded.installed_at, trust_tier = excluded.trust_tier, archive_sha256 = excluded.archive_sha256, sigstore_bundle_json = excluded.sigstore_bundle_json, signed_archive = excluded.signed_archive")
            .bind(r.bundle_id).bind(r.version).bind(r.publisher).bind(r.source_digest.to_vec()).bind(r.prepared_digest).bind(r.prepared_bytes).bind(r.installed_at).bind(trust_tier_label(r.trust_tier)).bind(r.archive_sha256.map(|s| s.to_vec())).bind(r.sigstore_bundle_json).bind(r.signed_archive)
            .execute(&mut **tx).await?;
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
        let prep = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            "test/native",
            vec![
                crate::bundle::SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: test/native, version: 1.0.0, publisher: test }\nruntime: { kind: native, abi_version: 3, library: native/libdemo.so, capabilities: [apis] }\ncli: [{ name: demo-fast, about: Fast CLI, api: status }]\n",
                ),
                crate::bundle::SourceFile::new("native/libdemo.so", lib_bytes),
            ],
        ))?;
        reg.install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [1; 32],
                prepared_digest: prep.digest().into(),
                prepared_bytes: prep.bytes().to_vec(),
                installed_at: 1,
            },
        )
        .await?;
        assert_eq!(
            std::fs::read(reg.native_library_path(&lib_sha).unwrap())?,
            lib_bytes
        );
        let (g, cats, unrd) = reg.verified_catalogs().await?;
        assert_eq!((g, cats.len(), unrd.len()), (1, 1, 0));
        assert_eq!(
            reg.verified_cli_entries().await?[0].cli[0].name,
            "demo-fast"
        );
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
        Ok(())
    }
}
