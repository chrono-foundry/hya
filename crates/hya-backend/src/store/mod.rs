//! `hya-store` — SQLite event log, replay-consistent projection cache, and auxiliary tables.

macro_rules! sql_exec { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query($s)$(.bind($a))*.execute($ex).await }; }
macro_rules! sql_opt { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query_as($s)$(.bind($a))*.fetch_optional($ex).await }; }
macro_rules! sql_all { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query_as($s)$(.bind($a))*.fetch_all($ex).await }; }
macro_rules! sql_one { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query_as($s)$(.bind($a))*.fetch_one($ex).await }; }
macro_rules! sql_sc { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query_scalar($s)$(.bind($a))*.fetch_one($ex).await }; }
macro_rules! sql_sc_opt { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query_scalar($s)$(.bind($a))*.fetch_optional($ex).await }; }
macro_rules! sql_sc_all { ($ex:expr, $s:expr $(, $a:expr)*) => { sqlx::query_scalar($s)$(.bind($a))*.fetch_all($ex).await }; }
macro_rules! dto {
    ($($(#[$m:meta])* struct $n:ident { $($f:ident : $t:ty),* $(,)? })*) => { $(
        $(#[$m])* pub struct $n { $(pub $f: $t),* }
        impl $n { #[allow(dead_code, clippy::too_many_arguments)] pub(crate) fn new($($f: $t),*) -> Self { Self { $($f),* } } }
    )* };
}

pub mod error {
    use hya_native_v3_wire::domain::{ProjectId, SessionId};
    use std::{path::PathBuf, sync::Arc, time::Duration};
    use thiserror::Error;

    macro_rules! define_errors {
        ($($msg:literal => $v:ident $({ $($(#[$fm:meta])* $f:ident : $t:ty),* })? $(($(#[$tm:meta])* $tt:ty))?;)*) => {
            #[derive(Clone, Error, Debug)]
            pub enum StoreError { $( #[error($msg)] $v $({ $($(#[$fm])* $f: $t),* })? $(($(#[$tm])* $tt))?, )* }
        };
    }

    define_errors! {
        "projection reducer: {0}" => Reducer(String);
        "sqlite: {0}" => Sqlite(#[source] Arc<sqlx::Error>);
        "migrate: {0}" => Migrate(#[source] Arc<sqlx::migrate::MigrateError>);
        "database at `{path}` uses an unsupported or pre-v2 schema ({reason})" => UnsupportedDatabase { path: String, reason: String };
        "json: {0}" => Json(#[source] Arc<serde_json::Error>);
        "event log decode failed for session {session} at sequence {seq}: {source}" => EventDecode { session: SessionId, seq: i64, #[source] source: Arc<serde_json::Error> };
        "session key data: {0}" => SessionKeyData(String);
        "bundle state: {0}" => BundleStateData(String);
        "bundle state `{bundle}` ({scope}/{key}) version conflict" => BundleStateConflict { bundle: String, scope: String, key: String };
        "bundle claim `{claim_key}` for bundle `{bundle}` is already held" => BundleClaimConflict { bundle: String, claim_key: String };
        "bundle claim `{claim_key}` for bundle `{bundle}` is stale or expired" => StaleBundleClaim { bundle: String, claim_key: String };
        "session {session} log ends at {actual}, not the expected {expected}" => StaleSessionSeq { session: SessionId, expected: u64, actual: u64 };
        "bundle claim `{claim_key}` for bundle `{bundle}` has no active claim" => BundleClaimUnavailable { bundle: String, claim_key: String };
        "bundle claim data: {0}" => BundleClaimData(String);
        "invalid event: {0}" => InvalidEvent(String);
        "RUNTIME_OWNER_BUSY: runtime owner lock is already held" => RuntimeOwnerBusy;
        "RUNTIME_OWNER_CLAIM_REQUIRED: matching runtime owner claim is required" => RuntimeOwnerClaimRequired;
        "runtime owner lock {path}: {source}" => RuntimeOwnerLock { path: PathBuf, #[source] source: Arc<std::io::Error> };
        "model effort preference {field}: {detail}" => InvalidPreferenceData { field: &'static str, detail: String };
        "PROJECT_NAME_EMPTY: a project needs a non-empty name" => ProjectNameEmpty;
        "PROJECT_ROOTS_EMPTY: a project needs at least one root" => ProjectRootsEmpty;
        "PROJECT_ROOT_NOT_ABSOLUTE: {path:?} is not an absolute path" => ProjectRootNotAbsolute { path: String };
        "PROJECT_ROOT_INVALID: {path:?}: {reason}" => ProjectRootInvalid { path: String, reason: &'static str };
        "PROJECT_NOT_FOUND: project {project} does not exist" => ProjectNotFound { project: ProjectId };
        "PROJECT_IN_USE: project {project} has {sessions} non-archived session(s)" => ProjectInUse { project: ProjectId, sessions: u64 };
        "project data: {0}" => ProjectData(String);
        "storage timeout during {operation} after {timeout:?}" => StorageTimeout { operation: &'static str, timeout: Duration };
        "store is degraded: {reason}" => StoreDegraded { reason: String };
    }

    pub(crate) fn is_sqlite_storage_fault(err: &sqlx::Error) -> bool {
        match err {
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::WorkerCrashed => true,
            sqlx::Error::Database(db) => db
                .code()
                .and_then(|c| c.parse::<u32>().ok())
                .is_some_and(|c| matches!(c & 0xff, 3 | 5 | 6 | 8 | 10 | 11 | 13 | 14 | 15 | 26)),
            _ => false,
        }
    }
    impl StoreError {
        pub fn is_storage_fault(&self) -> bool {
            matches!(
                self,
                Self::StorageTimeout { .. } | Self::StoreDegraded { .. }
            ) || matches!(self, Self::Sqlite(e) if is_sqlite_storage_fault(e))
        }
    }
    macro_rules! from_arc { ($($t:ty => $v:ident;)*) => { $(
        impl From<$t> for StoreError { fn from(e: $t) -> Self { Self::$v(Arc::new(e)) } }
    )* }; }
    from_arc! { sqlx::Error => Sqlite; sqlx::migrate::MigrateError => Migrate; serde_json::Error => Json; }
}

pub mod paths {
    pub use crate::version::paths::*;
    #[must_use]
    pub fn user_cache_dir() -> Option<std::path::PathBuf> {
        crate::version::paths::cache_dir()
    }
}

mod cache;
mod tables;
mod writer;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use hya_native_v3_wire::domain::{
    Envelope, Event, EventSeq, FinishCause, FinishReason, ProjectFileChange, ProjectId,
    ProjectSessionChange, Projection, Role, SessionId, now_millis,
};
use sqlx::migrate::{MigrateError, Migration, MigrationSource, MigrationType, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::time::{Instant, timeout, timeout_at};

use cache::ProjectionCache;
use writer::{PlacementFeed, RuntimeOwnerLock, RuntimeOwnerState, Writer, acquire_lock, lock_err};

pub use cache::{
    DEFAULT_PROJECTION_CACHE_BYTES, ProjectionPinGuard, ReducerBatch, ReducerState,
    STATEFUL_REDUCER_BATCH_EVENTS, StateHandle, StatefulReducer, TranscriptChange,
    TranscriptChanges,
};
pub use error::StoreError;
pub use hya_native_v3_wire::domain::OwnerRunId;
pub use paths::user_cache_dir;
pub use tables::{
    AgentEffortPreference, AgentModelPreference, BundleClaim, BundleStateEntry, ClaimRequest,
    FileBlob, GuardedAppend, INTERRUPTED_REASON, InterruptedTurnRecovery, ModelEffortPreference,
    PendingResume, Project, ProjectSummary, SavedPermission, normalize_project_path,
};
pub use writer::{
    DatabasePaths, EXIT_DRAIN_TIMEOUT, ExitDrainReport, OPEN_TIMEOUT, READ_TIMEOUT,
    SessionPlacement, SessionPlacementChange, SessionPlacementObserver, StoreHealth, WRITE_TIMEOUT,
    WriteQueueConfig, WriteQueueMetrics, database_paths, validate_database_arg,
};

type Sid = SessionId;
type Pid = ProjectId;
type Env = Envelope;
type Ev = Event;
type Conn = SqliteConnection;
type Pool = SqlitePool;
pub(crate) type Res<T> = Result<T, StoreError>;
pub(crate) fn mlock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

const POOL_WAIT: Duration = Duration::from_secs(300);
pub type EmbeddedMigrations = &'static [(i64, &'static str, &'static str)];
type MigFut = std::pin::Pin<
    Box<dyn Future<Output = Result<Vec<Migration>, sqlx::error::BoxDynError>> + Send + 'static>,
>;
macro_rules! migs { ($($v:expr => $d:expr, $f:expr;)*) => { &[$(($v, $d, include_str!(concat!("../../migrations/", $f))),)*] }; }
const MIGRATIONS: EmbeddedMigrations = migs! {
    1 => "init", "0001_init.sql"; 2 => "session fence claims", "0002_session_fence_claims.sql";
    3 => "session fence holder", "0003_session_fence_holder.sql"; 4 => "bundle state scope version", "0004_bundle_state_scope_version.sql";
    5 => "project changes indexes", "0005_project_changes_indexes.sql"; 6 => "permission grant index", "0006_permission_grant_index.sql";
    7 => "session archive lookup", "0007_session_archive_lookup.sql";
};

pub async fn embedded_migrator(m: EmbeddedMigrations) -> Result<Migrator, MigrateError> {
    #[derive(Debug)]
    struct Emb(EmbeddedMigrations);
    impl MigrationSource<'static> for Emb {
        fn resolve(self) -> MigFut {
            let v = self.0.iter().map(|&(v, d, s)| {
                Migration::new(v, d.into(), MigrationType::Simple, s.into(), false)
            });
            Box::pin(futures::future::ready(Ok(v.collect())))
        }
    }
    Migrator::new(Emb(m)).await
}

fn is_open_fault(err: &StoreError) -> bool {
    match err {
        StoreError::RuntimeOwnerBusy | StoreError::UnsupportedDatabase { .. } => false,
        StoreError::RuntimeOwnerLock { source, .. } => {
            source.kind() != std::io::ErrorKind::InvalidInput
        }
        StoreError::Migrate(m) => matches!(
            m.as_ref(),
            MigrateError::Execute(e) | MigrateError::ExecuteMigration(e, _)
                if error::is_sqlite_storage_fault(e)
        ),
        other => other.is_storage_fault(),
    }
}

fn writer_opts() -> SqlitePoolOptions {
    use sqlx::{Connection as _, TransactionManager as _};
    type Tm = <sqlx::Sqlite as sqlx::Database>::TransactionManager;
    SqlitePoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .max_lifetime(None)
        .idle_timeout(None)
        .after_release(|c, _| {
            Box::pin(async move {
                if Tm::get_transaction_depth(c) == 0 {
                    return Ok(true);
                }
                c.ping().await?;
                Ok(Tm::get_transaction_depth(c) == 0 || Tm::rollback(c).await.is_ok())
            })
        })
}

fn reader_opts(max: u32) -> SqlitePoolOptions {
    SqlitePoolOptions::new()
        .max_connections(max)
        .acquire_timeout(POOL_WAIT)
        .test_before_acquire(false)
        .max_lifetime(None)
        .idle_timeout(Some(Duration::from_secs(60)))
        .after_release(|c, _| {
            Box::pin(async move {
                c.lock_handle().await?.remove_progress_handler();
                Ok(true)
            })
        })
}

#[derive(Clone)]
pub struct SessionStore {
    writer_pool: Pool,
    read_pool: Pool,
    interactive_reads: Pool,
    writer: Option<Arc<Writer>>,
    read_timeout: Duration,
    runtime_owner: Arc<RuntimeOwnerState>,
    projections: Arc<ProjectionCache>,
    placements: Arc<PlacementFeed>,
    read_only: bool,
    project_changes_indexed: bool,
    memory_fallback: Option<Arc<(PathBuf, String)>>,
    exit_reported: Arc<AtomicBool>,
    _memory_keeper: Option<Arc<Mutex<Conn>>>,
}

tokio::task_local! {
    static INTERACTIVE_READ: ();
}

dto! {
    #[derive(Clone, Debug, PartialEq, Eq)] struct SessionInfo { session: Sid, started_millis: i64, updated_millis: i64, events: u64 }
}

fn change_args(p: Pid, lim: usize, ex: Option<Sid>) -> (String, Option<Vec<u8>>, i64) {
    (
        p.to_string(),
        ex.as_ref().map(Sid::storage_key),
        lim.clamp(1, 200) as i64,
    )
}

impl SessionStore {
    pub fn write_queue_metrics(&self) -> Option<WriteQueueMetrics> {
        self.writer.as_deref().map(Writer::metrics)
    }
    pub fn health(&self) -> StoreHealth {
        self.writer
            .as_deref()
            .map_or(StoreHealth::Healthy, Writer::health)
    }
    pub fn read_timeout(&self) -> Duration {
        self.read_timeout
    }
    pub fn memory_fallback(&self) -> Option<(&Path, &str)> {
        self.memory_fallback
            .as_deref()
            .map(|(p, r)| (p.as_path(), r.as_str()))
    }
    pub fn paths(&self) -> Option<&DatabasePaths> {
        self.runtime_owner.paths.as_ref()
    }
    pub fn claim_runtime_owner(&self, o: OwnerRunId) -> Res<()> {
        self.runtime_owner.claim(o)
    }
    pub fn release_runtime_owner(&self, o: OwnerRunId) -> Res<()> {
        self.runtime_owner.release(o)
    }
    pub(crate) fn require_runtime_owner(&self, o: OwnerRunId) -> Res<()> {
        self.runtime_owner.require(o)
    }
    pub fn observe_session_placements(&self, obs: &Arc<SessionPlacementObserver>) {
        mlock(&self.placements.observers).push(Arc::downgrade(obs))
    }
    pub fn pin_projection(&self, s: Sid) -> ProjectionPinGuard {
        self.projections.pin(s)
    }
    pub fn track_transcript(&self, s: Sid) -> TranscriptChanges {
        self.projections.track(s)
    }
    pub fn projection_cache_under_pressure(&self) -> bool {
        {
            let st = mlock(&self.projections.state);
            st.pinned_bytes > st.budget
        }
    }
    pub fn cached_parent(&self, s: Sid) -> Option<Option<Sid>> {
        self.projections
            .get(s)
            .and_then(|b| b.projection.session.id.map(|_| b.projection.session.parent))
    }
    pub fn set_stateful_reducers(&self, r: Vec<Arc<dyn StatefulReducer>>) -> Res<()> {
        self.projections.set_stateful_reducers(r)
    }

    pub async fn connect(p: &str) -> Res<Self> {
        Self::connect_cfg(p, WRITE_TIMEOUT, READ_TIMEOUT, WriteQueueConfig::default()).await
    }
    pub async fn connect_with_write_queue_config(p: &str, c: WriteQueueConfig) -> Res<Self> {
        Self::connect_cfg(p, WRITE_TIMEOUT, READ_TIMEOUT, c).await
    }
    #[doc(hidden)]
    pub async fn connect_with_timeouts(p: &str, wt: Duration, rt: Duration) -> Res<Self> {
        Self::connect_cfg(p, wt, rt, WriteQueueConfig::default()).await
    }
    #[doc(hidden)]
    pub async fn connect_with_write_timeout(p: &str, t: Duration) -> Res<Self> {
        Self::connect_cfg(p, t, t, WriteQueueConfig::default()).await
    }
    pub async fn connect_runtime(p: &str) -> Res<Self> {
        Self::connect_rt(p, OPEN_TIMEOUT, WRITE_TIMEOUT, READ_TIMEOUT)
            .await
            .map_err(|(e, _)| e)
    }
    pub async fn begin_transaction(&self) -> Res<StoreTransaction<'_>> {
        self.begin_tx(true).await
    }
    pub(crate) async fn internal_tx(&self) -> Res<StoreTransaction<'_>> {
        self.begin_tx(false).await
    }
    pub async fn append_events(&self, s: Sid, evs: Vec<Ev>) -> Res<Vec<Env>> {
        self.append_batch_with_blobs(Vec::new(), evs.into_iter().map(|e| (s, e)).collect())
            .await
    }
    pub async fn replay(&self, s: Sid) -> Res<Vec<Env>> {
        self.replay_page(s, 0, 0).await
    }
    pub async fn delete_session(&self, s: Sid) -> Res<bool> {
        self.delete_where(s, None).await.map(|(d, _)| d)
    }
    pub async fn delete_session_tree(&self, s: Sid) -> Res<(bool, Vec<Sid>)> {
        self.delete_where(s, None).await
    }
    pub async fn delete_session_tree_at(&self, s: Sid, seq: EventSeq) -> Res<(bool, Vec<Sid>)> {
        self.delete_where(s, Some(seq)).await
    }
    pub async fn read_projection_core(&self, s: Sid) -> Res<Arc<Projection>> {
        Ok(self.cached_base(s).await?.projection)
    }
    pub async fn read_projection(&self, s: Sid) -> Res<Projection> {
        Ok(Projection::clone(&*self.read_projection_shared(s).await?))
    }
    pub async fn read_projection_shared(&self, s: Sid) -> Res<Arc<Projection>> {
        self.cached_base(s).await?.render()
    }
    pub(crate) async fn warm_projection(&self, s: Sid) -> Res<()> {
        self.read_projection_core(s).await.map(drop)
    }
    pub async fn list_sessions(&self) -> Res<Vec<SessionInfo>> {
        self.list_sessions_in(None).await
    }

    pub fn with_projection_cache_budget(self, b: std::num::NonZeroUsize) -> Self {
        let mut st = mlock(&self.projections.state);
        st.budget = b.get();
        st.evict();
        drop(st);
        self
    }
    pub fn with_projection_snapshot_interval(self, n: u64) -> Self {
        self.projections
            .snap_interval
            .store(n.max(1), Ordering::Relaxed);
        self
    }
    pub async fn with_interactive_reads<T>(&self, f: impl Future<Output = T>) -> T {
        INTERACTIVE_READ.scope((), f).await
    }
    pub async fn with_projection<R>(&self, s: Sid, f: impl FnOnce(&Projection) -> R) -> Res<R> {
        Ok(f(&*self.read_projection_shared(s).await?))
    }

    fn build(
        pools: (Pool, Pool, Pool),
        read_timeout: Duration,
        owner: RuntimeOwnerState,
        flags: (bool, bool),
        _memory_keeper: Option<Arc<Mutex<Conn>>>,
    ) -> Self {
        Self {
            writer_pool: pools.0,
            read_pool: pools.1,
            interactive_reads: pools.2,
            writer: None,
            read_timeout,
            runtime_owner: Arc::new(owner),
            projections: Arc::new(ProjectionCache::new()),
            placements: Arc::default(),
            read_only: flags.0,
            project_changes_indexed: flags.1,
            memory_fallback: None,
            exit_reported: Arc::default(),
            _memory_keeper,
        }
    }

    async fn connect_cfg(p: &str, wt: Duration, rt: Duration, cfg: WriteQueueConfig) -> Res<Self> {
        match database_paths(p).map_err(|s| lock_err(Some(Path::new(p)), s))? {
            Some(paths) => Self::connect_file(paths, None, wt, rt, cfg).await,
            None => Self::connect_memory().await,
        }
    }

    async fn connect_file(
        paths: DatabasePaths,
        lock: Option<RuntimeOwnerLock>,
        wt: Duration,
        rt: Duration,
        cfg: WriteQueueConfig,
    ) -> Res<Self> {
        let w = SqliteConnectOptions::new()
            .filename(&paths.database)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(POOL_WAIT)
            .foreign_keys(true)
            .pragma("journal_size_limit", "67108864");
        let wp = writer_opts()
            .acquire_timeout(POOL_WAIT)
            .connect_with(w.clone())
            .await?;
        Self::migrate(&wp, &paths.database.display().to_string()).await?;
        let busy = wt.min(POOL_WAIT);
        wp.set_connect_options(w.busy_timeout(busy));
        sql_exec!(&wp, &format!("PRAGMA busy_timeout = {}", busy.as_millis()))?;
        let r = SqliteConnectOptions::new()
            .filename(&paths.database)
            .read_only(true)
            .busy_timeout(rt.min(POOL_WAIT));
        let rpo = reader_opts(16);
        let ir = rpo.clone().max_connections(2).connect_lazy_with(r.clone());
        let mut s = Self::build(
            (wp.clone(), rpo.connect_lazy_with(r), ir),
            rt,
            RuntimeOwnerState::file(paths.clone(), lock),
            (false, true),
            None,
        );
        s.writer = Some(
            Writer::start(
                paths.database,
                wp,
                Arc::clone(&s.projections),
                Arc::clone(&s.placements),
                wt,
                cfg,
            )
            .await?,
        );
        Ok(s)
    }

    async fn connect_rt(
        p: &str,
        ot: Duration,
        wt: Duration,
        rt: Duration,
    ) -> Result<Self, (StoreError, PathBuf)> {
        let fb = PathBuf::from(p);
        if let Err(s) = validate_database_arg(p) {
            return Err((lock_err(Some(Path::new(p)), s), fb));
        }
        if p.is_empty() || p == ":memory:" {
            return Self::connect_memory().await.map_err(|e| (e, fb));
        }
        let (owned, resolved) = (p.to_string(), Arc::new(Mutex::new(None)));
        let r2 = Arc::clone(&resolved);
        let opened = timeout(ot, async move {
            let (paths, lock) = tokio::task::spawn_blocking(move || -> Res<_> {
                let p = Path::new(&owned);
                let paths = database_paths(&owned)
                    .map_err(|s| lock_err(Some(p), s))?
                    .ok_or_else(|| lock_err(Some(p), std::io::ErrorKind::InvalidInput.into()))?;
                *mlock(&r2) = Some(paths.database.clone());
                Ok((paths.clone(), acquire_lock(&paths)?))
            })
            .await
            .unwrap_or_else(|_| Err(StoreError::from(sqlx::Error::WorkerCrashed)))?;
            Self::connect_file(paths, Some(lock), wt, rt, WriteQueueConfig::default()).await
        })
        .await;
        let rp = mlock(&resolved).take().unwrap_or(fb);
        match opened {
            Ok(Ok(s)) => Ok(s),
            Ok(Err(e)) => Err((e, rp)),
            Err(_) => Err((
                StoreError::StorageTimeout {
                    operation: "open",
                    timeout: ot,
                },
                rp,
            )),
        }
    }

    pub async fn connect_runtime_or_memory(p: &str) -> Res<Self> {
        match Self::connect_rt(p, OPEN_TIMEOUT, WRITE_TIMEOUT, READ_TIMEOUT).await {
            Ok(s) => Ok(s),
            Err((e, _)) if !is_open_fault(&e) => Err(e),
            Err((e, path)) => {
                let mut s = Self::connect_memory().await?;
                s.read_timeout = READ_TIMEOUT;
                let reason = e.to_string().replace(['\n', '\r'], " ").trim().into();
                s.memory_fallback = Some(Arc::new((path, reason)));
                Ok(s)
            }
        }
    }

    pub async fn drain_for_exit(&self, t: Duration) -> ExitDrainReport {
        if let Some(info) = &self.memory_fallback {
            let q1 =
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(payload AS BLOB))), 0) FROM event_log";
            let ev: Option<(i64, i64)> = sql_one!(&self.read_pool, q1).ok();
            let blob: Option<u64> = sql_sc!(
                &self.read_pool,
                "SELECT COALESCE(SUM(size), 0) FROM file_blob"
            )
            .ok()
            .and_then(|v: i64| u64::try_from(v).ok());
            let events = ev.as_ref().and_then(|(c, _)| u64::try_from(*c).ok());
            let bytes = ev
                .and_then(|(_, b)| u64::try_from(b).ok())
                .zip(blob)
                .map(|(e, b)| e.saturating_add(b));
            return ExitDrainReport::InMemoryFallback {
                path: info.0.clone(),
                events,
                bytes,
                reason: info.1.clone(),
            };
        }
        match &self.writer {
            Some(w) => w.drain_for_exit(t).await,
            None => ExitDrainReport::Clean,
        }
    }

    pub async fn drain_and_report_exit(&self, t: Duration) -> ExitDrainReport {
        let rep = self.drain_for_exit(t).await;
        if let Some(l) = rep.format_stderr_line()
            && !self.exit_reported.swap(true, Ordering::AcqRel)
        {
            eprintln!("{l}");
        }
        rep
    }

    pub async fn connect_read_only(p: &str) -> Res<Self> {
        let Some(paths) = database_paths(p).map_err(|s| lock_err(Some(Path::new(p)), s))? else {
            return Self::connect_memory().await;
        };
        let o = SqliteConnectOptions::new()
            .filename(&paths.database)
            .read_only(true)
            .busy_timeout(READ_TIMEOUT);
        let pool = reader_opts(16).connect_with(o).await?;
        let (mut c, m) = (pool.acquire().await?, embedded_migrator(MIGRATIONS).await?);
        Self::check_schema(&mut c, &m, &paths.database.display().to_string()).await?;
        let q = "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'session_file_change')";
        let idx: bool = sql_sc!(&mut *c, q)?;
        Ok(Self::build(
            (pool.clone(), pool.clone(), pool),
            READ_TIMEOUT,
            RuntimeOwnerState::memory(),
            (true, idx),
            None,
        ))
    }

    pub async fn connect_memory() -> Res<Self> {
        let o = SqliteConnectOptions::from_str("sqlite::memory:")?
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let (keeper, pool) = (
            sqlx::ConnectOptions::connect(&o).await?,
            writer_opts().connect_with(o.clone()).await?,
        );
        Self::migrate(&pool, "<memory>").await?;
        let ir = writer_opts().connect_lazy_with(o);
        Ok(Self::build(
            (pool.clone(), pool, ir),
            READ_TIMEOUT,
            RuntimeOwnerState::memory(),
            (false, true),
            Some(Arc::new(Mutex::new(keeper))),
        ))
    }

    async fn check_schema(conn: &mut Conn, m: &Migrator, db: &str) -> Res<()> {
        let q = "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'";
        let tables: Vec<String> = sql_sc_all!(&mut *conn, q)?;
        if tables.is_empty() {
            return Ok(());
        }
        let check = |ok: bool, r: &str| {
            ok.then_some(())
                .ok_or_else(|| StoreError::UnsupportedDatabase {
                    path: db.into(),
                    reason: r.into(),
                })
        };
        let has = |n: &str| tables.iter().any(|t| t == n);
        check(
            !has("resident_actor_claim"),
            "legacy v1 table `resident_actor_claim` is present",
        )?;
        check(has("_sqlx_migrations"), "missing `_sqlx_migrations` table")?;
        let csum: Option<Vec<u8>> = sql_sc_opt!(
            &mut *conn,
            "SELECT checksum FROM _sqlx_migrations WHERE version = 1 AND success = 1"
        )?;
        check(
            csum.as_deref() == Some(m.migrations[0].checksum.as_ref()),
            "v1 baseline checksum mismatch",
        )?;
        check(has("schema_meta"), "missing `schema_meta` table")?;
        let ver: Option<String> = sql_sc_opt!(
            &mut *conn,
            "SELECT value FROM schema_meta WHERE key = 'format_version'"
        )?;
        if ver.as_deref() != Some("2") {
            let found = ver.as_deref().unwrap_or("missing");
            check(
                false,
                &format!("expected schema_meta.format_version = 2, found `{found}`"),
            )?;
        }
        Ok(())
    }

    async fn migrate(pool: &Pool, db: &str) -> Res<()> {
        let m = embedded_migrator(MIGRATIONS).await?;
        let target = m.migrations.iter().map(|m| m.version).max().unwrap_or(0);
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        Self::check_schema(&mut tx, &m, db).await?;
        m.run_direct(&mut *tx).await?;
        if target > 0 {
            sql_exec!(&mut *tx, &format!("PRAGMA user_version = {target}"))?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn owned_tx(&self, o: OwnerRunId) -> Res<StoreTransaction<'_>> {
        self.require_runtime_owner(o)?;
        let tx = self.internal_tx().await?;
        self.require_runtime_owner(o)?;
        Ok(tx)
    }

    pub(crate) async fn in_tx<T>(
        &self,
        f: impl AsyncFnOnce(&mut StoreTransaction<'_>) -> Res<T>,
    ) -> Res<T> {
        let mut tx = self.internal_tx().await?;
        let out = f(&mut tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    async fn begin_tx(&self, raw: bool) -> Res<StoreTransaction<'_>> {
        let (tx, guard, memory_guard) = if let Some(w) = &self.writer {
            let (tx, g) = w.acquire_tx(raw).await?;
            (tx, Some(g), None)
        } else {
            let mg = Arc::clone(&self.placements.memory_writer)
                .lock_owned()
                .await;
            (
                self.writer_pool.begin_with("BEGIN IMMEDIATE").await?,
                None,
                Some(mg),
            )
        };
        Ok(StoreTransaction {
            tx,
            committed_events: Vec::new(),
            raw_sql: false,
            guard,
            memory_guard,
            placements: Arc::clone(&self.placements),
            projections: Arc::clone(&self.projections),
            _marker: std::marker::PhantomData,
        })
    }

    pub async fn append_event(&self, s: Sid, ev: &Ev) -> Res<(EventSeq, i64)> {
        let env = self
            .append_events(s, vec![ev.clone()])
            .await?
            .pop()
            .ok_or_else(|| StoreError::from(sqlx::Error::RowNotFound))?;
        Ok((env.seq, env.ts_millis))
    }
    pub async fn append_interactive_event(&self, s: Sid, ev: Ev) -> Res<Vec<Env>> {
        if let Some(w) = &self.writer {
            return w.submit_append(Vec::new(), vec![(s, ev)], true).await;
        }
        self.append_events(s, vec![ev]).await
    }

    pub async fn replay_tree(&self, root: Sid) -> Res<Vec<Env>> {
        let queued = self
            .writer
            .as_deref()
            .map(Writer::batches)
            .unwrap_or_default();
        let sql = "WITH RECURSIVE tree(id) AS (SELECT ? UNION SELECT s.id FROM session s JOIN tree t ON s.parent_id = t.id) SELECT seq, session_id, ts, payload FROM event_log WHERE session_id IN (SELECT id FROM tree) ORDER BY seq";
        let rows: Vec<(i64, Vec<u8>, i64, String)> = self
            .run_read_bounded("replay_tree", async |c| {
                Ok(sql_all!(c, sql, root.storage_key())?)
            })
            .await?;
        let (mut sessions, mut envs) = (HashSet::from([root]), Vec::with_capacity(rows.len()));
        for (seq, sk, ts, p) in rows {
            let s = decode_session_key(&sk)?;
            sessions.insert(s);
            envs.push(decode_env(s, seq, ts, &p)?);
        }
        if !queued.is_empty() {
            for (_, env, _) in queued.iter().flat_map(|b| b.iter()) {
                if let Ev::SessionCreated {
                    session,
                    parent: Some(p),
                    ..
                } = env.event
                    && sessions.contains(&p)
                {
                    sessions.insert(session);
                }
            }
            envs.extend(
                queued
                    .iter()
                    .flat_map(|b| b.iter())
                    .filter(|(s, _, _)| sessions.contains(s))
                    .map(|(_, e, _)| e.clone()),
            );
            envs.sort_unstable_by_key(|e| e.seq);
            envs.dedup_by_key(|e| e.seq);
        }
        Ok(envs)
    }

    pub async fn replay_page(&self, s: Sid, after: u64, limit: u32) -> Res<Vec<Env>> {
        let queued = self.writer.as_deref().map(|w| w.queued_envs(s, after));
        let sql = "SELECT seq, ts, payload FROM event_log WHERE session_id = ? AND seq > ? ORDER BY seq LIMIT ?";
        let (aft, lim) = (
            i64::try_from(after).unwrap_or(i64::MAX),
            if limit == 0 { -1 } else { i64::from(limit) },
        );
        let rows: Vec<(i64, i64, String)> = self
            .run_read_bounded("replay_page", async |c| {
                Ok(sql_all!(c, sql, s.storage_key(), aft, lim)?)
            })
            .await?;
        let mut out: Vec<Env> = rows
            .into_iter()
            .map(|(seq, ts, p)| decode_env(s, seq, ts, &p))
            .collect::<Res<_>>()?;
        if let Some(tail) = queued {
            let max = out.last().map_or(after, |e| e.seq.0);
            for env in tail.into_iter().filter(|e| e.seq.0 > max) {
                if limit > 0 && out.len() >= limit as usize {
                    break;
                }
                out.push(env);
            }
        }
        Ok(out)
    }

    pub async fn session_exists(&self, s: Sid) -> Res<bool> {
        if self
            .writer
            .as_deref()
            .is_some_and(|w| !w.queued_envs(s, 0).is_empty())
        {
            return Ok(true);
        }
        let cached = || {
            self.projections
                .get(s)
                .is_some_and(|b| b.projection.session.id.is_some())
        };
        if self.writer.as_deref().is_some_and(Writer::is_degraded) && cached() {
            return Ok(true);
        }
        let sql = "SELECT EXISTS(SELECT 1 FROM event_log WHERE session_id = ? LIMIT 1)";
        let res = self
            .run_read_bounded("session_exists", async |c| -> Res<bool> {
                Ok(sql_sc!(c, sql, s.storage_key())?)
            })
            .await;
        match res {
            Err(StoreError::StoreDegraded { .. }) if cached() => Ok(true),
            other => other,
        }
    }

    pub async fn list_child_sessions(&self, parent: Sid) -> Res<Vec<Sid>> {
        let queued = self
            .writer
            .as_deref()
            .map(Writer::batches)
            .unwrap_or_default();
        let sql = "SELECT id FROM session WHERE parent_id = ? ORDER BY rowid";
        let rows: Vec<Vec<u8>> = self
            .run_read_bounded("list_child_sessions", async |c| {
                Ok(sql_sc_all!(c, sql, parent.storage_key())?)
            })
            .await?;
        let (mut out, mut seen) = (
            Vec::with_capacity(rows.len()),
            HashSet::with_capacity(rows.len()),
        );
        for raw in rows {
            let c = decode_session_key(&raw)?;
            if seen.insert(c) {
                out.push(c);
            }
        }
        for (_, env, _) in queued.iter().flat_map(|b| b.iter()) {
            if let Ev::SessionCreated {
                session,
                parent: Some(p),
                ..
            } = env.event
                && p == parent
                && seen.insert(session)
            {
                out.push(session);
            }
        }
        Ok(out)
    }

    async fn delete_where(&self, s: Sid, last_seq: Option<EventSeq>) -> Res<(bool, Vec<Sid>)> {
        let (key, mut tx) = (s.storage_key(), self.begin_transaction().await?);
        let res = match last_seq {
            None => sql_exec!(&mut *tx, "DELETE FROM event_log WHERE session_id = ?", &key)?,
            Some(ls) => {
                let q = "DELETE FROM event_log WHERE session_id = ? AND (SELECT MAX(seq) FROM event_log WHERE session_id = ?) = ?";
                sql_exec!(
                    &mut *tx,
                    q,
                    &key,
                    &key,
                    i64::try_from(ls.0).unwrap_or(i64::MAX)
                )?
            }
        };
        let deleted = res.rows_affected() > 0;
        if !deleted && last_seq.is_some() {
            tx.rollback().await?;
            return Ok((false, Vec::new()));
        }
        let tq = "WITH RECURSIVE tree(id) AS (SELECT ? UNION SELECT s.id FROM session s JOIN tree t ON s.parent_id = t.id) SELECT id FROM tree";
        let tree_keys: Vec<Vec<u8>> = sql_sc_all!(&mut *tx, tq, &key)?;
        let sessions: Vec<Sid> = tree_keys
            .iter()
            .map(|k| decode_session_key(k))
            .collect::<Res<_>>()?;
        for tk in &tree_keys {
            for t in [
                "event_log",
                "open_assistant_message",
                "pending_resume",
                "projection_snapshot",
                "file_blob",
                "session_file_change",
            ] {
                sql_exec!(
                    &mut *tx,
                    &format!("DELETE FROM {t} WHERE session_id = ?"),
                    tk.as_slice()
                )?;
            }
        }
        let dq = "WITH RECURSIVE tree(id) AS (SELECT ? UNION SELECT s.id FROM session s JOIN tree t ON s.parent_id = t.id) DELETE FROM session WHERE id IN (SELECT id FROM tree)";
        sql_exec!(&mut *tx, dq, &key)?;
        Ok((deleted, tx.commit_with_deleted(sessions).await?))
    }

    pub async fn find_sessions_with_extension_event(&self, b: &str, k: &str) -> Res<Vec<Sid>> {
        if let StoreHealth::Degraded { reason } = self.health() {
            return Err(StoreError::StoreDegraded { reason });
        }
        let q = "SELECT DISTINCT session_id FROM event_log WHERE json_extract(payload, '$.type') = 'extension' AND json_extract(payload, '$.bundle') = ? AND json_extract(payload, '$.kind') = ? ORDER BY session_id";
        self.run_read_bounded("find_sessions_with_extension", async |c| {
            let keys: Vec<Vec<u8>> = sql_sc_all!(c, q, b, k)?;
            keys.iter().map(|k| decode_session_key(k)).collect()
        })
        .await
    }

    pub(crate) fn read_pool_checked(&self) -> Res<&Pool> {
        if let Some(w) = &self.writer {
            w.check_disk_readable()?;
        }
        Ok(if INTERACTIVE_READ.try_with(|()| ()).is_ok() {
            &self.interactive_reads
        } else {
            &self.read_pool
        })
    }

    pub(crate) async fn run_read_bounded<T>(
        &self,
        op: &'static str,
        read: impl AsyncFnOnce(&mut Conn) -> Res<T>,
    ) -> Res<T> {
        let t = self
            .writer
            .as_deref()
            .filter(|w| w.is_degraded())
            .map_or(self.read_timeout, |w| {
                self.read_timeout.min(w.write_timeout)
            });
        let dl = Instant::now() + t;
        let res = timeout_at(dl, async {
            let mut c = self.read_pool_checked()?.acquire().await?;
            if self.writer.is_some() || self.read_only {
                c.lock_handle()
                    .await?
                    .set_progress_handler(1_000, move || Instant::now() < dl);
            }
            read(&mut c).await
        })
        .await;
        let is_int = |e: &sqlx::Error| {
            e.as_database_error()
                .and_then(|d| d.code())
                .is_some_and(|c| c.parse() == Ok(libsqlite3_sys::SQLITE_INTERRUPT))
        };
        match res {
            Err(_) => Err(StoreError::StorageTimeout {
                operation: op,
                timeout: t,
            }),
            Ok(Err(StoreError::Sqlite(e))) if is_int(&e) => Err(StoreError::StorageTimeout {
                operation: op,
                timeout: t,
            }),
            Ok(r) => r,
        }
    }

    async fn cached_base(&self, s: Sid) -> Res<cache::Base> {
        loop {
            let ep = self.projections.epoch.load(Ordering::Acquire);
            if let Some(b) = self.projections.get(s)
                && self
                    .writer
                    .as_deref()
                    .is_some_and(|w| w.is_cache_fresh(s, b.projection.last_seq))
            {
                return Ok(b);
            }
            let queued = self
                .writer
                .as_deref()
                .map(|w| w.queued_envs(s, 0))
                .unwrap_or_default();
            let (reg, cached) = (self.projections.stateful(), self.projections.get(s));
            let sig = reg.signature();
            let loaded = self
                .run_read_bounded("read_projection", async |c| {
                    let base = match cached {
                        Some(b) => Some(b),
                        None => cache::load_base(c, s, &sig, &reg).await?,
                    };
                    cache::load_tail(c, s, base).await
                })
                .await;
            let (base, disk_tail, rebuilt) = match loaded {
                Ok(v) => v,
                Err(e) if e.is_storage_fault() => return self.projections.get(s).ok_or(e),
                Err(e) => return Err(e),
            };
            let dmax = disk_tail
                .last()
                .map_or(base.projection.last_seq, |e| e.seq.0);
            let extra: Vec<_> = queued.into_iter().filter(|e| e.seq.0 > dmax).collect();
            let upd = self.projections.apply_tail_and_store(
                s,
                base,
                rebuilt,
                (&disk_tail, &extra),
                (&reg, ep),
            )?;
            if self.projections.epoch.load(Ordering::Acquire) != ep {
                continue;
            }
            if let Some(w) = &self.writer
                && extra.is_empty()
            {
                w.record_disk_seq(s, upd.projection.last_seq);
            }
            let seq = upd.projection.last_seq;
            if extra.is_empty()
                && !self.read_only
                && INTERACTIVE_READ.try_with(|()| ()).is_err()
                && seq > upd.persisted_seq
                && upd.unpersisted >= self.projections.snap_interval.load(Ordering::Relaxed)
                && let Ok(view) = upd.render()
                && let Ok(payload) =
                    view.encode_snapshot_with(&self.projections.stateful().signature())
            {
                let _ = self
                    .in_tx(async |tx| {
                        let cur = || self.projections.epoch.load(Ordering::Acquire);
                        if cur() == ep && cache::persist_snapshot(tx, s, seq, &payload).await? {
                            let mut st = mlock(&self.projections.state);
                            if cur() == ep
                                && let Some(e) = st.map.get_mut(&s)
                                && e.projection.last_seq == seq
                            {
                                (e.persisted_seq, e.unpersisted) = (seq, 0);
                            }
                        }
                        Ok(())
                    })
                    .await;
            }
            return Ok(upd);
        }
    }

    pub async fn list_sessions_in(&self, project: Option<Pid>) -> Res<Vec<SessionInfo>> {
        let pid = project.map(|p| p.to_string());
        let s1 = "SELECT session_id, MIN(ts), MAX(ts), COUNT(*) FROM event_log GROUP BY session_id ORDER BY MAX(ts) DESC, session_id DESC";
        let s2 = "SELECT e.session_id, MIN(e.ts), MAX(e.ts), COUNT(*) FROM event_log e JOIN session s ON s.id = e.session_id WHERE s.project_id = ? GROUP BY e.session_id ORDER BY MAX(e.ts) DESC, e.session_id DESC";
        let rows: Vec<(Vec<u8>, i64, i64, i64)> = self
            .run_read_bounded("list_sessions", async |c| {
                Ok(match &pid {
                    None => sql_all!(c, s1)?,
                    Some(p) => sql_all!(c, s2, p)?,
                })
            })
            .await?;
        decode_infos(rows)
    }

    pub async fn list_sessions_in_since(
        &self,
        p: Pid,
        since: i64,
        lim: usize,
        ex: Option<Sid>,
    ) -> Res<Vec<SessionInfo>> {
        let q = "SELECT e.session_id, MIN(e.ts), MAX(e.ts), COUNT(*) FROM event_log e JOIN session s ON s.id = e.session_id WHERE s.project_id = ? AND e.session_id IS NOT ? GROUP BY e.session_id HAVING MAX(e.ts) >= ? ORDER BY MAX(e.ts) DESC, e.session_id DESC LIMIT ?";
        let (pid, ek, l) = change_args(p, lim, ex);
        let rows: Vec<(Vec<u8>, i64, i64, i64)> = self
            .run_read_bounded("list_sessions_in_since", async |c| {
                Ok(sql_all!(c, q, &pid, &ek, since, l)?)
            })
            .await?;
        decode_infos(rows)
    }

    pub async fn project_session_changes(
        &self,
        p: Pid,
        since: i64,
        lim: usize,
        ex: Option<Sid>,
    ) -> Res<Vec<ProjectSessionChange>> {
        if !self.project_changes_indexed {
            let rows = self.list_sessions_in_since(p, since, lim, ex).await?;
            return Ok(rows
                .into_iter()
                .map(|r| ProjectSessionChange {
                    session: r.session,
                    updated_ms: r.updated_millis,
                })
                .collect());
        }
        let q = "SELECT id, last_event_ts FROM session WHERE project_id = ? AND last_event_ts >= ? AND id IS NOT ? ORDER BY last_event_ts DESC, id DESC LIMIT ?";
        let (pid, ek, l) = change_args(p, lim, ex);
        self.run_read_bounded("project_session_changes", async |c| {
            let rows: Vec<(Vec<u8>, i64)> = sql_all!(c, q, &pid, since, &ek, l)?;
            rows.into_iter()
                .map(|(k, updated_ms)| {
                    Ok(ProjectSessionChange {
                        session: decode_session_key(&k)?,
                        updated_ms,
                    })
                })
                .collect()
        })
        .await
    }

    pub async fn project_file_changes(
        &self,
        p: Pid,
        since: i64,
        lim: usize,
        ex: Option<Sid>,
    ) -> Res<Vec<ProjectFileChange>> {
        let q = if self.project_changes_indexed {
            "SELECT session_id, ts, path, created FROM (SELECT f.session_id, f.ts, f.path, f.created, ROW_NUMBER() OVER (PARTITION BY f.path ORDER BY f.ts DESC, f.seq DESC) AS rn FROM session s CROSS JOIN session_file_change f ON f.session_id = s.id WHERE s.project_id = ?1 AND s.last_event_ts >= ?2 AND f.ts >= ?2 AND s.id IS NOT ?3) WHERE rn = 1 ORDER BY ts DESC, path ASC LIMIT ?4"
        } else {
            "SELECT session_id, ts, path, created FROM (SELECT e.session_id, e.ts, f.value ->> '$.path' AS path, (f.value ->> '$.before.kind') IS 'absent' AS created, ROW_NUMBER() OVER (PARTITION BY f.value ->> '$.path' ORDER BY e.ts DESC, e.seq DESC, f.key) AS rn FROM event_log e JOIN session s ON s.id = e.session_id, json_each(e.payload, '$.files') f WHERE s.project_id = ? AND e.ts >= ? AND e.session_id IS NOT ? AND e.payload ->> '$.type' = 'files_changed') WHERE rn = 1 AND path IS NOT NULL ORDER BY ts DESC, path ASC LIMIT ?"
        };
        let (pid, ek, l) = change_args(p, lim, ex);
        self.run_read_bounded("project_file_changes", async |c| {
            let rows: Vec<(Vec<u8>, i64, String, bool)> = sql_all!(c, q, &pid, since, &ek, l)?;
            rows.into_iter()
                .map(|(k, changed_ms, path, created)| {
                    Ok(ProjectFileChange {
                        path,
                        session: decode_session_key(&k)?,
                        changed_ms,
                        created,
                    })
                })
                .collect()
        })
        .await
    }

    pub async fn session_info(&self, s: Sid) -> Res<Option<SessionInfo>> {
        let q = "SELECT MIN(ts), MAX(ts), COUNT(*) FROM event_log WHERE session_id = ?";
        let (st, up, n): (Option<i64>, Option<i64>, i64) = self
            .run_read_bounded("session_info", async |c| {
                Ok(sql_one!(c, q, s.storage_key())?)
            })
            .await?;
        Ok((n > 0).then(|| SessionInfo::new(s, st.unwrap_or(0), up.unwrap_or(0), n as u64)))
    }
}

pub(crate) fn validate_event_for_append(ev: &Ev) -> Res<()> {
    if let Ev::Extension { bundle, kind, .. } = ev
        && (bundle.trim().is_empty() || kind.trim().is_empty())
    {
        return Err(StoreError::InvalidEvent(
            "extension event `bundle` and `kind` must be non-empty".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn insert_event_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    s: Sid,
    ev: &Ev,
    fixed: Option<(Option<u64>, i64, &str)>,
) -> Res<(EventSeq, i64)> {
    let owned;
    let (exp, ts, payload) = match fixed {
        Some((seq, ts, p)) => (
            seq.map(|n| {
                i64::try_from(n)
                    .map_err(|_| StoreError::from(sqlx::Error::Protocol("seq overflow".into())))
            })
            .transpose()?,
            ts,
            p,
        ),
        None => {
            validate_event_for_append(ev)?;
            owned = serde_json::to_string(ev)?;
            (None, now_millis(), owned.as_str())
        }
    };
    let sk = s.storage_key();
    let seq: i64 = sql_sc!(
        &mut **tx,
        "INSERT INTO event_log (seq, session_id, payload, ts) VALUES (?, ?, ?, ?) RETURNING seq",
        exp,
        &sk,
        payload,
        ts
    )?;
    match ev {
        Ev::SessionCreated {
            session,
            parent,
            agent,
            model,
            workdir,
            project,
            kind,
        } => {
            let q = "INSERT OR IGNORE INTO session (id, parent_id, agent, model, workdir, title, permission, created_at, updated_at, project_id, kind, last_event_ts) VALUES (?, ?, ?, ?, ?, NULL, '{}', ?, ?, ?, ?, (SELECT MAX(ts) FROM event_log WHERE session_id = ?))";
            let (ck, pk, pj) = (
                session.storage_key(),
                parent.as_ref().map(Sid::storage_key),
                project.as_ref().map(ToString::to_string),
            );
            sql_exec!(
                &mut **tx,
                q,
                &ck,
                pk,
                agent.as_str(),
                model.as_str(),
                workdir,
                ts,
                ts,
                pj,
                kind.as_str(),
                &ck
            )?;
        }
        Ev::MessageStarted {
            message,
            role: Role::Assistant,
            ..
        } => {
            sql_exec!(
                &mut **tx,
                "INSERT OR IGNORE INTO open_assistant_message (session_id, message_id) VALUES (?, ?)",
                &sk,
                message.as_uuid().to_string()
            )?;
            sql_exec!(
                &mut **tx,
                "DELETE FROM pending_resume WHERE session_id = ?",
                &sk
            )?;
        }
        Ev::MessageFinished {
            message,
            role,
            finish,
            cause,
            ..
        } => {
            sql_exec!(
                &mut **tx,
                "DELETE FROM open_assistant_message WHERE session_id = ? AND message_id = ?",
                &sk,
                message.as_uuid().to_string()
            )?;
            if *role == Role::Assistant
                && *finish == FinishReason::Cancelled
                && *cause == Some(FinishCause::Shutdown)
            {
                let p = cache::fold_plain(tx, s).await?;
                if p.session.id.is_some() && p.session.parent.is_none() && !p.session.is_archived()
                {
                    let q2 = "INSERT INTO pending_resume (session_id, message_id, created_at) VALUES (?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET message_id = excluded.message_id, prompt_message_id = NULL, created_at = excluded.created_at";
                    sql_exec!(&mut **tx, q2, &sk, message.to_string(), ts)?;
                }
            }
        }
        _ => {}
    }
    Ok((EventSeq(seq.max(0) as u64), ts))
}

pub struct StoreTransaction<'a> {
    tx: sqlx::Transaction<'static, sqlx::Sqlite>,
    committed_events: Vec<(Sid, Env)>,
    raw_sql: bool,
    guard: Option<writer::RawTxGuard>,
    memory_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    placements: Arc<PlacementFeed>,
    projections: Arc<ProjectionCache>,
    _marker: std::marker::PhantomData<&'a ()>,
}
impl std::fmt::Debug for StoreTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreTransaction")
            .field("committed_events", &self.committed_events.len())
            .finish()
    }
}
impl std::ops::Deref for StoreTransaction<'_> {
    type Target = Conn;
    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}
impl std::ops::DerefMut for StoreTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.raw_sql = true;
        &mut self.tx
    }
}
impl StoreTransaction<'_> {
    pub(crate) fn inner_mut(&mut self) -> &mut sqlx::Transaction<'static, sqlx::Sqlite> {
        &mut self.tx
    }
    pub(crate) fn record_event(&mut self, s: Sid, env: Env) {
        if let Some(g) = &mut self.guard {
            g.record_session(s);
        }
        self.committed_events.push((s, env));
    }
    pub async fn commit(self) -> Res<()> {
        self.commit_impl(Vec::new(), async {}).await.map(drop)
    }
    pub async fn commit_then<T: Send + 'static>(
        self,
        f: impl Future<Output = T> + Send + 'static,
    ) -> Res<T> {
        self.commit_impl(Vec::new(), f).await.map(|(_, v)| v)
    }
    async fn commit_with_deleted(self, del: Vec<Sid>) -> Res<Vec<Sid>> {
        self.commit_impl(del, async {}).await.map(|(d, ())| d)
    }
    async fn commit_impl<T: Send + 'static>(
        self,
        deleted: Vec<Sid>,
        on_commit: impl Future<Output = T> + Send + 'static,
    ) -> Res<(Vec<Sid>, T)> {
        let Self {
            mut tx,
            mut committed_events,
            raw_sql,
            guard,
            memory_guard,
            placements,
            projections,
            ..
        } = self;
        tokio::spawn(async move {
            let mut db_max_seq = 0u64;
            if raw_sql && (guard.is_some() || placements.observed()) {
                let mut kept = Vec::new();
                let chk = "SELECT EXISTS(SELECT 1 FROM event_log WHERE seq = ? AND session_id = ? AND ts = ? AND payload = ?)";
                for (s, env) in committed_events {
                    let j = serde_json::to_string(&env.event)?;
                    if sql_sc!(&mut *tx, chk, env.seq.0 as i64, s.storage_key(), env.ts_millis, j)? {
                        kept.push((s, env));
                    }
                }
                committed_events = kept;
                let max_s: i64 = sql_sc!(&mut *tx, "SELECT COALESCE(MAX(seq), 0) FROM event_log")?;
                db_max_seq = max_s.max(0) as u64;
            }
            tx.commit().await?;
            if let Some(g) = guard {
                g.finish_commit(&committed_events, &deleted, db_max_seq);
            }
            if !deleted.is_empty() {
                projections.remove_all(deleted.iter().copied());
            }
            projections.apply_live_envelopes(&committed_events);
            committed_events.iter().for_each(|(_, e)| placements.event(e));
            placements.deleted(&deleted);
            drop(memory_guard);
            Ok((deleted, on_commit.await))
        })
        .await
        .map_err(|e| StoreError::from(sqlx::Error::Protocol(format!("commit task failed: {e}"))))?
    }
    pub async fn rollback(mut self) -> Res<()> {
        self.tx.rollback().await?;
        drop(self.guard.take());
        Ok(())
    }
}

pub async fn append_event_in_transaction(
    tx: &mut StoreTransaction<'_>,
    s: Sid,
    ev: Ev,
) -> Res<Env> {
    let (seq, ts_millis) = insert_event_in_tx(tx.inner_mut(), s, &ev, None).await?;
    let env = Env {
        seq,
        ts_millis,
        event: ev,
    };
    tx.record_event(s, env.clone());
    Ok(env)
}

pub(crate) async fn replay_projection(
    cache: &ProjectionCache,
    tx: &mut StoreTransaction<'_>,
    s: Sid,
) -> Res<Arc<Projection>> {
    let reg = cache.stateful();
    let base = match cache.get(s) {
        Some(b) => Some(b),
        None => cache::load_base(tx, s, &reg.signature(), &reg).await?,
    };
    let (mut base, tail, _) = cache::load_tail(tx, s, base).await?;
    if !tail.is_empty() {
        cache::apply_tail(s, &mut base, &reg, tail.iter(), None)?;
    }
    base.render()
}

fn decode_infos(rows: Vec<(Vec<u8>, i64, i64, i64)>) -> Res<Vec<SessionInfo>> {
    rows.into_iter()
        .map(|(k, st, up, n)| {
            Ok(SessionInfo::new(
                decode_session_key(&k)?,
                st,
                up,
                n.max(0) as u64,
            ))
        })
        .collect()
}

pub(crate) fn decode_session_key(key: &[u8]) -> Res<Sid> {
    let raw = std::str::from_utf8(key)
        .map_err(|e| StoreError::SessionKeyData(format!("invalid UTF-8 key {key:?}: {e}")))?;
    raw.parse()
        .map_err(|e| StoreError::SessionKeyData(format!("invalid key {raw:?}: {e}")))
}

pub(crate) fn decode_env(session: Sid, seq: i64, ts_millis: i64, payload: &str) -> Res<Env> {
    let event = serde_json::from_str(payload).map_err(|s| StoreError::EventDecode {
        session,
        seq,
        source: Arc::new(s),
    })?;
    Ok(Env {
        seq: EventSeq(seq.max(0) as u64),
        ts_millis,
        event,
    })
}
