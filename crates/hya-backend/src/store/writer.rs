//! Direct serialized SQLite writer, runtime-owner lock, and live placement feed.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::num::{NonZeroU16, NonZeroU32};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use hya_native_v3_wire::domain::{
    Envelope, Event, EventSeq, OwnerRunId, ProjectId, SessionId, now_millis,
};
use sqlx::{SqlitePool, Transaction};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant as TokInstant, timeout_at};

use crate::store::cache::ProjectionCache;
use crate::store::{Res, SessionStore, StoreError, decode_session_key, mlock};

pub const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
pub const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

type Sid = SessionId;
type Env = Envelope;
type Permits = (Option<OwnedSemaphorePermit>, Option<OwnedSemaphorePermit>);
pub(crate) type BlobItem = (Sid, String, Vec<u8>);
pub(crate) type AssignedEvent = (Sid, Env, String);

dto! {
    #[derive(Clone, Copy, Debug)] struct WriteQueueConfig { max_queue_ops: NonZeroU16, max_queue_bytes: NonZeroU32 }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)] struct WriteQueueMetrics { depth: usize, queued_bytes: usize, raw_tx_requests: u64, degraded: bool }
    #[derive(Clone, Debug, PartialEq, Eq)] struct DatabasePaths { database: PathBuf, lock: PathBuf, discovery: PathBuf, log: PathBuf, stop: PathBuf, relay_identity: PathBuf }
    struct SessionPlacement { is_root: bool, project: Option<ProjectId>, archived: bool, archive_seq: EventSeq }
}
pub type SessionPlacementObserver = dyn Fn(SessionPlacementChange) + Send + Sync;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExitDrainReport {
    Clean,
    Recovered {
        path: PathBuf,
        reason: String,
    },
    Unpersisted {
        path: PathBuf,
        events: u64,
        bytes: u64,
        reason: String,
    },
    InMemoryFallback {
        path: PathBuf,
        events: Option<u64>,
        bytes: Option<u64>,
        reason: String,
    },
}

impl ExitDrainReport {
    pub fn format_stderr_line(&self) -> Option<String> {
        Some(match self {
            Self::Clean => return None,
            Self::Recovered { path, reason } => format!(
                "hya: store {} recovered after storage fault ({reason}); all events persisted",
                path.display()
            ),
            Self::Unpersisted {
                path,
                events,
                bytes,
                reason,
            } => format!(
                "hya: store {} left {events} event(s) ({bytes} bytes, blobs included) unpersisted at exit: {reason}",
                path.display()
            ),
            Self::InMemoryFallback {
                path,
                events,
                bytes,
                reason,
            } => {
                let c = events.zip(*bytes).map_or_else(
                    || "unknown event/byte count".into(),
                    |(e, b)| format!("{e} event(s), {b} bytes, blobs included"),
                );
                format!(
                    "hya: store {} ran in memory; nothing was persisted ({c}): {reason}",
                    path.display()
                )
            }
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreHealth {
    Healthy,
    Degraded { reason: String },
}

#[derive(Clone, Copy, Debug)]
pub enum SessionPlacementChange {
    Created(Sid, Option<Sid>, Option<ProjectId>),
    Archived(Sid, EventSeq, bool),
    Deleted(Sid),
}

impl Default for WriteQueueConfig {
    fn default() -> Self {
        Self::new(
            NonZeroU16::MIN.saturating_add(255),
            NonZeroU32::MIN.saturating_add(8 * 1024 * 1024 - 1),
        )
    }
}

struct Pending {
    blobs: Vec<BlobItem>,
    events: Arc<Vec<AssignedEvent>>,
    bytes: usize,
    _permits: Permits,
}

#[derive(Default)]
struct State {
    next_seq: u64,
    pending: VecDeque<Pending>,
    degraded: Option<String>,
    ever_degraded: Option<String>,
    halted: Option<String>,
    session_seqs: HashMap<Sid, u64>,
    raw_tx_requests: u64,
}
impl State {
    fn note_degraded(&mut self, r: String) {
        self.degraded.get_or_insert_with(|| r.clone());
        self.ever_degraded.get_or_insert(r);
    }
    fn deg_err(&self) -> Option<StoreError> {
        self.degraded
            .as_ref()
            .or(self.halted.as_ref())
            .map(|r| StoreError::StoreDegraded { reason: r.clone() })
    }
    fn record_committed(&mut self, pairs: &[(Sid, Env)], del: &[Sid], db_max: u64) {
        self.next_seq = self.next_seq.max(db_max);
        for (s, e) in pairs {
            self.next_seq = self.next_seq.max(e.seq.0);
            let c = self.session_seqs.entry(*s).or_insert(0);
            *c = (*c).max(e.seq.0);
        }
        del.iter().for_each(|s| {
            self.session_seqs.remove(s);
        });
    }
    fn drained(&self, p: &Path) -> ExitDrainReport {
        match &self.ever_degraded {
            Some(r) => ExitDrainReport::Recovered {
                path: p.to_path_buf(),
                reason: r.clone(),
            },
            None => ExitDrainReport::Clean,
        }
    }
    fn unpersisted(&self, p: &Path, reason: String) -> ExitDrainReport {
        let events = self.pending.iter().map(|b| b.events.len() as u64).sum();
        let bytes = self
            .pending
            .iter()
            .map(|b| {
                b.events.iter().map(|(_, _, j)| j.len() as u64).sum::<u64>()
                    + b.blobs.iter().map(|(_, _, d)| d.len() as u64).sum::<u64>()
            })
            .sum();
        ExitDrainReport::Unpersisted {
            path: p.to_path_buf(),
            events,
            bytes,
            reason,
        }
    }
}

pub(crate) struct Writer {
    path: PathBuf,
    pool: SqlitePool,
    projections: Arc<ProjectionCache>,
    placements: Arc<PlacementFeed>,
    pub(crate) write_timeout: Duration,
    op_sem: Arc<Semaphore>,
    byte_sem: Arc<Semaphore>,
    max_bytes: usize,
    lock: Arc<tokio::sync::Mutex<()>>,
    state: Mutex<State>,
}

pub(crate) struct RawTxGuard {
    _lock: OwnedMutexGuard<()>,
    w: Arc<Writer>,
    touched: Vec<Sid>,
    ok: bool,
}
impl RawTxGuard {
    pub(crate) fn record_session(&mut self, s: Sid) {
        if !self.touched.contains(&s) {
            self.touched.push(s);
        }
    }
    pub(crate) fn finish_commit(mut self, evs: &[(Sid, Env)], del: &[Sid], db_max: u64) {
        self.ok = true;
        mlock(&self.w.state).record_committed(evs, del, db_max);
    }
}
impl Drop for RawTxGuard {
    fn drop(&mut self) {
        if !self.ok {
            let mut st = mlock(&self.w.state);
            self.touched.iter().for_each(|s| {
                st.session_seqs.remove(s);
            });
        }
    }
}

impl Writer {
    pub(crate) async fn start(
        path: PathBuf,
        pool: SqlitePool,
        projections: Arc<ProjectionCache>,
        placements: Arc<PlacementFeed>,
        write_timeout: Duration,
        cfg: WriteQueueConfig,
    ) -> Res<Arc<Self>> {
        let max_seq: i64 = sql_sc!(&pool, "SELECT COALESCE(MAX(seq), 0) FROM event_log")?;
        let max_bytes = cfg.max_queue_bytes.get() as usize;
        let state = State {
            next_seq: max_seq.max(0) as u64,
            ..State::default()
        };
        Ok(Arc::new(Self {
            path,
            pool,
            projections,
            placements,
            write_timeout,
            max_bytes,
            op_sem: Arc::new(Semaphore::new(usize::from(cfg.max_queue_ops.get()))),
            byte_sem: Arc::new(Semaphore::new(max_bytes)),
            lock: Arc::new(tokio::sync::Mutex::new(())),
            state: Mutex::new(state),
        }))
    }
    fn publish(&self, pairs: &[(Sid, Env)]) {
        if !pairs.is_empty() {
            self.projections.apply_live_envelopes(pairs);
            pairs.iter().for_each(|(_, e)| self.placements.event(e));
        }
    }
    pub(crate) fn is_degraded(&self) -> bool {
        mlock(&self.state).deg_err().is_some()
    }
    pub(crate) fn check_disk_readable(&self) -> Res<()> {
        mlock(&self.state).halted.as_ref().map_or(Ok(()), |r| {
            Err(StoreError::StoreDegraded { reason: r.clone() })
        })
    }
    pub(crate) fn is_cache_fresh(&self, s: Sid, seq: u64) -> bool {
        mlock(&self.state).session_seqs.get(&s) == Some(&seq)
    }
    pub(crate) fn batches(&self) -> Vec<Arc<Vec<AssignedEvent>>> {
        mlock(&self.state)
            .pending
            .iter()
            .map(|e| Arc::clone(&e.events))
            .collect()
    }

    pub(crate) fn health(&self) -> StoreHealth {
        match mlock(&self.state).deg_err() {
            Some(StoreError::StoreDegraded { reason }) => StoreHealth::Degraded { reason },
            _ => StoreHealth::Healthy,
        }
    }
    pub(crate) fn metrics(&self) -> WriteQueueMetrics {
        let st = mlock(&self.state);
        WriteQueueMetrics::new(
            st.pending.len(),
            st.pending.iter().map(|e| e.bytes).sum(),
            st.raw_tx_requests,
            st.deg_err().is_some(),
        )
    }
    pub(crate) fn record_disk_seq(&self, s: Sid, seq: u64) {
        if seq > 0 {
            let mut st = mlock(&self.state);
            let c = st.session_seqs.entry(s).or_insert(0);
            *c = (*c).max(seq);
        }
    }
    pub(crate) fn queued_envs(&self, s: Sid, after: u64) -> Vec<Env> {
        let st = mlock(&self.state);
        st.pending
            .iter()
            .flat_map(|e| e.events.iter())
            .filter(|(id, e, _)| *id == s && e.seq.0 > after)
            .map(|(_, e, _)| e.clone())
            .collect()
    }
    pub(crate) fn queued_blob(&self, s: Sid, h: &str) -> Option<Vec<u8>> {
        mlock(&self.state)
            .pending
            .iter()
            .flat_map(|e| &e.blobs)
            .find(|(id, k, _)| *id == s && k == h)
            .map(|(_, _, b)| b.clone())
    }
    pub(crate) fn queued_blob_sizes(&self, s: Sid) -> HashMap<String, u64> {
        mlock(&self.state)
            .pending
            .iter()
            .flat_map(|e| &e.blobs)
            .filter(|(id, _, _)| *id == s)
            .map(|(_, h, b)| (h.clone(), b.len() as u64))
            .collect()
    }

    async fn flush_locked(&self) -> Res<bool> {
        let batch: Vec<_> = mlock(&self.state)
            .pending
            .iter()
            .map(|e| (e.blobs.clone(), Arc::clone(&e.events)))
            .collect();
        if batch.is_empty() {
            return Ok(false);
        }
        let n = batch.len();
        let res: Res<()> = async {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for (blobs, evs) in &batch {
                for (s, h, c) in blobs {
                    crate::store::tables::insert_file_blob(&mut *tx, *s, h, c).await?;
                }
                for (s, env, p) in evs.iter() {
                    crate::store::insert_event_in_tx(
                        &mut tx,
                        *s,
                        &env.event,
                        Some((Some(env.seq.0), env.ts_millis, p.as_str())),
                    )
                    .await?;
                }
            }
            tx.commit().await?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => {
                let mut st = mlock(&self.state);
                st.pending.drain(..n);
                if st.pending.is_empty() && st.halted.is_none() {
                    st.degraded = None;
                }
                Ok(true)
            }
            Err(e) if e.is_storage_fault() => {
                mlock(&self.state).note_degraded(e.to_string());
                Err(e)
            }
            Err(e) => {
                let mut st = mlock(&self.state);
                batch
                    .iter()
                    .flat_map(|(_, evs)| evs.iter())
                    .for_each(|(s, _, _)| {
                        st.session_seqs.remove(s);
                    });
                st.halted = Some(e.to_string());
                Err(e)
            }
        }
    }

    fn ram_ack(
        &self,
        blobs: Vec<BlobItem>,
        enc: Vec<(Sid, Event, String)>,
        bytes: usize,
        _permits: Permits,
        reason: Option<String>,
    ) -> Res<Vec<Env>> {
        let ts = now_millis();
        let assigned = {
            let mut st = mlock(&self.state);
            if let Some(r) = &st.halted {
                return Err(StoreError::StoreDegraded { reason: r.clone() });
            }
            if let Some(r) = reason {
                st.note_degraded(r);
            }
            let evs: Vec<AssignedEvent> = enc
                .into_iter()
                .map(|(s, event, j)| {
                    st.next_seq += 1;
                    let seq = st.next_seq;
                    st.session_seqs.insert(s, seq);
                    (
                        s,
                        Env {
                            seq: EventSeq(seq),
                            ts_millis: ts,
                            event,
                        },
                        j,
                    )
                })
                .collect();
            let arc = Arc::new(evs);
            st.pending.push_back(Pending {
                blobs,
                events: Arc::clone(&arc),
                bytes,
                _permits,
            });
            arc
        };
        let pairs: Vec<_> = assigned.iter().map(|(s, e, _)| (*s, e.clone())).collect();
        self.publish(&pairs);
        Ok(pairs.into_iter().map(|(_, e)| e).collect())
    }

    pub(crate) async fn submit_append(
        &self,
        blobs: Vec<BlobItem>,
        events: Vec<(Sid, Event)>,
        interactive: bool,
    ) -> Res<Vec<Env>> {
        let mut enc = Vec::with_capacity(events.len());
        let mut bytes: usize = blobs.iter().map(|(_, h, b)| h.len() + b.len()).sum();
        for (s, ev) in events {
            crate::store::validate_event_for_append(&ev)?;
            let j = serde_json::to_string(&ev)?;
            bytes = bytes.saturating_add(j.len());
            enc.push((s, ev, j));
        }
        let permits = if interactive {
            (None, None)
        } else {
            let cl = |_| StoreError::from(sqlx::Error::PoolClosed);
            let p1 = Arc::clone(&self.op_sem).acquire_owned().await.map_err(cl)?;
            let ch = bytes.min(self.max_bytes) as u32;
            let p2 = if ch > 0 {
                Some(
                    Arc::clone(&self.byte_sem)
                        .acquire_many_owned(ch)
                        .await
                        .map_err(cl)?,
                )
            } else {
                None
            };
            (Some(p1), p2)
        };
        let check = || -> Res<bool> {
            let st = mlock(&self.state);
            if let Some(r) = &st.halted {
                return Err(StoreError::StoreDegraded { reason: r.clone() });
            }
            Ok(st.degraded.is_some() || !st.pending.is_empty())
        };
        if check()? {
            return self.ram_ack(blobs, enc, bytes, permits, None);
        }
        let dl = TokInstant::now() + self.write_timeout;
        let Ok(guard) = timeout_at(dl, self.lock.lock()).await else {
            return self.ram_ack(
                blobs,
                enc,
                bytes,
                permits,
                Some(format!("write stalled past {:?}", self.write_timeout)),
            );
        };
        if check()? {
            drop(guard);
            return self.ram_ack(blobs, enc, bytes, permits, None);
        }
        let wt = self.write_timeout;
        let res: Res<Vec<(Sid, Env)>> = async {
            let mut tx = timeout_at(dl, self.pool.begin_with("BEGIN IMMEDIATE"))
                .await
                .map_err(|_| StoreError::StorageTimeout {
                    operation: "append",
                    timeout: wt,
                })??;
            for (s, h, c) in &blobs {
                crate::store::tables::insert_file_blob(&mut *tx, *s, h, c).await?;
            }
            let (ts, mut out) = (now_millis(), Vec::with_capacity(enc.len()));
            for (s, ev, j) in &enc {
                let (seq, ts_millis) =
                    crate::store::insert_event_in_tx(&mut tx, *s, ev, Some((None, ts, j.as_str())))
                        .await?;
                out.push((
                    *s,
                    Env {
                        seq,
                        ts_millis,
                        event: ev.clone(),
                    },
                ));
            }
            tx.commit().await?;
            Ok(out)
        }
        .await;
        match res {
            Ok(pairs) => {
                mlock(&self.state).record_committed(&pairs, &[], 0);
                drop(guard);
                self.publish(&pairs);
                Ok(pairs.into_iter().map(|(_, e)| e).collect())
            }
            Err(e) if e.is_storage_fault() => {
                drop(guard);
                self.ram_ack(blobs, enc, bytes, permits, Some(e.to_string()))
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn acquire_tx(
        self: &Arc<Self>,
        raw: bool,
    ) -> Res<(Transaction<'static, sqlx::Sqlite>, RawTxGuard)> {
        {
            let mut st = mlock(&self.state);
            if raw {
                st.raw_tx_requests += 1;
            }
            if let Some(e) = st.deg_err() {
                return Err(e);
            }
        }
        let dl = TokInstant::now() + self.write_timeout;
        let to = || StoreError::StorageTimeout {
            operation: "begin_transaction",
            timeout: self.write_timeout,
        };
        let _lock = timeout_at(dl, Arc::clone(&self.lock).lock_owned())
            .await
            .map_err(|_| to())?;
        while !mlock(&self.state).pending.is_empty() {
            if let Some(e) = mlock(&self.state).deg_err() {
                return Err(e);
            }
            timeout_at(dl, self.flush_locked())
                .await
                .map_err(|_| to())??;
        }
        if let Some(e) = mlock(&self.state).deg_err() {
            return Err(e);
        }
        let tx = timeout_at(dl, self.pool.begin_with("BEGIN IMMEDIATE"))
            .await
            .map_err(|_| to())??;
        Ok((
            tx,
            RawTxGuard {
                _lock,
                w: Arc::clone(self),
                touched: Vec::new(),
                ok: false,
            },
        ))
    }

    pub(crate) async fn drain_for_exit(&self, timeout: Duration) -> ExitDrainReport {
        let dl = TokInstant::now() + timeout;
        loop {
            {
                let st = mlock(&self.state);
                if st.pending.is_empty() {
                    return st.drained(&self.path);
                }
                if let Some(r) = &st.halted {
                    return st.unpersisted(&self.path, r.clone());
                }
            }
            let r = timeout_at(dl, async {
                let _g = self.lock.lock().await;
                self.flush_locked().await
            })
            .await;
            if let Ok(Err(e)) = &r
                && e.is_storage_fault()
                && TokInstant::now() < dl
            {
                let _ = timeout_at(dl, tokio::time::sleep(Duration::from_millis(25))).await;
                continue;
            }
            let st = mlock(&self.state);
            if st.pending.is_empty() {
                return st.drained(&self.path);
            }
            if let Some(h) = &st.halted {
                return st.unpersisted(&self.path, h.clone());
            }
            if matches!(r, Ok(Ok(_))) {
                continue;
            }
            let reason = st
                .degraded
                .clone()
                .unwrap_or_else(|| format!("drain timed out after {timeout:?}"));
            return st.unpersisted(&self.path, reason);
        }
    }
}

// --- Runtime owner lock & canonical database paths ---

pub(crate) struct RuntimeOwnerLock(File);
impl Drop for RuntimeOwnerLock {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
    }
}

pub(crate) struct RuntimeOwnerState {
    pub(crate) paths: Option<DatabasePaths>,
    state: Mutex<(Option<OwnerRunId>, Option<RuntimeOwnerLock>)>,
}
impl RuntimeOwnerState {
    pub(crate) fn memory() -> Self {
        Self {
            paths: None,
            state: Mutex::new((None, None)),
        }
    }
    pub(crate) fn file(p: DatabasePaths, l: Option<RuntimeOwnerLock>) -> Self {
        Self {
            paths: Some(p),
            state: Mutex::new((None, l)),
        }
    }
    pub(crate) fn claim(&self, o: OwnerRunId) -> Res<()> {
        let mut s = mlock(&self.state);
        if let Some(cur) = s.0 {
            return if cur == o {
                Ok(())
            } else {
                Err(StoreError::RuntimeOwnerBusy)
            };
        }
        if s.1.is_none() {
            s.1 = self.paths.as_ref().map(acquire_lock).transpose()?;
        }
        s.0 = Some(o);
        Ok(())
    }
    pub(crate) fn require(&self, o: OwnerRunId) -> Res<()> {
        if mlock(&self.state).0 == Some(o) {
            Ok(())
        } else {
            Err(StoreError::RuntimeOwnerClaimRequired)
        }
    }
    pub(crate) fn release(&self, o: OwnerRunId) -> Res<()> {
        let mut s = mlock(&self.state);
        match s.0 {
            Some(cur) if cur == o => {
                *s = (None, None);
                Ok(())
            }
            Some(_) => Err(StoreError::RuntimeOwnerBusy),
            None => Ok(()),
        }
    }
}

pub fn validate_database_arg(db: &str) -> std::io::Result<()> {
    if db.starts_with("file:") || db.starts_with("sqlite:") {
        let m = "database URIs are not supported; use a plain filesystem path or :memory:";
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, m));
    }
    Ok(())
}

pub fn database_paths(db: &str) -> std::io::Result<Option<DatabasePaths>> {
    validate_database_arg(db)?;
    if db.is_empty() || db == ":memory:" {
        return Ok(None);
    }
    let database = resolve_path(Path::new(db), &mut 40)?;
    let w = |s: &str| {
        let mut p = database.as_os_str().to_owned();
        p.push(s);
        PathBuf::from(p)
    };
    Ok(Some(DatabasePaths::new(
        database.clone(),
        w(".runtime-owner.lock"),
        w(".server.json"),
        w(".server.log"),
        w(".server.stop"),
        w(".relay-identity.json"),
    )))
}

fn resolve_path(path: &Path, left: &mut usize) -> std::io::Result<PathBuf> {
    let mut out = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) => out.push(c.as_os_str()),
            Component::Normal(name) => {
                out.push(name);
                match fs::symlink_metadata(&out) {
                    Ok(m) if m.file_type().is_symlink() => {
                        if *left == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "too many symlinks",
                            ));
                        }
                        *left -= 1;
                        let target = fs::read_link(&out)?;
                        out.pop();
                        out = resolve_path(&out.join(target), left)?;
                    }
                    Ok(_) => out = fs::canonicalize(&out)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn lock_err(path: Option<&Path>, source: std::io::Error) -> StoreError {
    StoreError::RuntimeOwnerLock {
        path: path.map_or_else(|| PathBuf::from("<memory>"), Path::to_path_buf),
        source: Arc::new(source),
    }
}

pub(crate) fn acquire_lock(paths: &DatabasePaths) -> Res<RuntimeOwnerLock> {
    let p = &paths.lock;
    let le = |s| lock_err(Some(p), s);
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(le(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "symlink lock",
        )));
    }
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true);
    #[cfg(unix)]
    o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let file = o.open(p).map_err(le)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(le)?;
    let dl = Instant::now() + Duration::from_millis(200);
    loop {
        match file.try_lock() {
            Ok(()) => {
                let lock = RuntimeOwnerLock(file);
                lock.0.set_len(0).map_err(le)?;
                for stale in [&paths.stop, &paths.discovery] {
                    if let Err(e) = fs::remove_file(stale)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(lock_err(Some(stale), e));
                    }
                }
                writeln!(&lock.0, "{}", std::process::id()).map_err(le)?;
                return Ok(lock);
            }
            Err(TryLockError::WouldBlock) => {
                match file.try_lock_shared() {
                    Ok(()) => file.unlock().map_err(le)?,
                    Err(TryLockError::WouldBlock) => return Err(StoreError::RuntimeOwnerBusy),
                    Err(TryLockError::Error(s)) => return Err(le(s)),
                }
                if Instant::now() >= dl {
                    return Err(StoreError::RuntimeOwnerBusy);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::Error(s)) => return Err(le(s)),
        }
    }
}

// --- Session placement feed ---

#[derive(Default)]
pub(crate) struct PlacementFeed {
    pub(crate) observers: Mutex<Vec<Weak<SessionPlacementObserver>>>,
    pub(crate) memory_writer: Arc<tokio::sync::Mutex<()>>,
}
impl PlacementFeed {
    pub(crate) fn observed(&self) -> bool {
        !mlock(&self.observers).is_empty()
    }
    pub(crate) fn event(&self, env: &Env) {
        let ch = match env.event {
            Event::SessionCreated {
                session,
                parent,
                project,
                ..
            } => SessionPlacementChange::Created(session, parent, project),
            Event::SessionArchived { session, .. } => {
                SessionPlacementChange::Archived(session, env.seq, true)
            }
            Event::SessionUnarchived { session } => {
                SessionPlacementChange::Archived(session, env.seq, false)
            }
            _ => return,
        };
        self.publish(ch);
    }
    pub(crate) fn deleted(&self, ids: &[Sid]) {
        ids.iter()
            .for_each(|&id| self.publish(SessionPlacementChange::Deleted(id)));
    }
    fn publish(&self, ch: SessionPlacementChange) {
        mlock(&self.observers).retain(|w| {
            w.upgrade().is_some_and(|f| {
                f(ch);
                true
            })
        });
    }
}

impl SessionStore {
    pub async fn session_placements(&self) -> Res<HashMap<Sid, SessionPlacement>> {
        let queued = self
            .writer
            .as_deref()
            .map(Writer::batches)
            .unwrap_or_default();
        let sql = "SELECT s.id, s.parent_id IS NULL, s.project_id, a.seq, json_extract(a.payload, '$.type') FROM session s LEFT JOIN event_log a ON a.seq = (SELECT seq FROM event_log WHERE session_id = s.id AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END IN ('session_archived', 'session_unarchived') ORDER BY seq DESC LIMIT 1)";
        type Row = (Vec<u8>, bool, Option<String>, Option<i64>, Option<String>);
        let rows: Vec<Row> = self
            .run_read_bounded("session_placements", async |c| Ok(sql_all!(c, sql)?))
            .await?;
        let mut out = HashMap::with_capacity(rows.len());
        for (raw, is_root, proj, aseq, akind) in rows {
            let id = decode_session_key(&raw)?;
            let project = proj.as_deref().map(str::parse).transpose().map_err(|e| {
                StoreError::SessionKeyData(format!("invalid project for {id}: {e}"))
            })?;
            out.insert(
                id,
                SessionPlacement::new(
                    is_root,
                    project,
                    akind.as_deref() == Some("session_archived"),
                    EventSeq(aseq.unwrap_or(0) as u64),
                ),
            );
        }
        for (_, env, _) in queued.iter().flat_map(|b| b.iter()) {
            let arch = match env.event {
                Event::SessionCreated {
                    session,
                    parent,
                    project,
                    ..
                } => {
                    out.entry(session).or_insert_with(|| {
                        SessionPlacement::new(parent.is_none(), project, false, EventSeq(0))
                    });
                    continue;
                }
                Event::SessionArchived { .. } => true,
                Event::SessionUnarchived { .. } => false,
                _ => continue,
            };
            if let Some(s) = env.event.session()
                && let Some(r) = out.get_mut(&s)
                && env.seq > r.archive_seq
            {
                (r.archived, r.archive_seq) = (arch, env.seq);
            }
        }
        Ok(out)
    }
}
