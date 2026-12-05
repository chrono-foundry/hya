//! Auxiliary SQLite tables: claims, bundle_state, blobs, permissions, preferences, projects, resume/recovery.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use hya_native_v3_wire::domain::permission::{PermissionGrantScope, PermissionRevocation};
use hya_native_v3_wire::domain::{
    AgentName, Envelope, Event, EventSeq, FinishCause, FinishReason, MessageId, OwnerRunId, PartId,
    PartProjection, ProjectId, Role, SessionId, ToolPartState, now_millis,
};
use serde_json::Value;
use sqlx::SqliteConnection;

use crate::store::{
    Res, SessionStore, StoreError, StoreTransaction, append_event_in_transaction,
    decode_session_key, replay_projection,
};

type Sid = SessionId;
type Pid = ProjectId;
type Env = Envelope;
type Ev = Event;
type Conn = SqliteConnection;
type Tx<'a> = StoreTransaction<'a>;
type OptVal<'a> = Option<&'a Value>;
type ClaimRow = (String, String, String, i64, Option<i64>, String, i64, i64);
type BsRow = (String, String, String, Vec<u8>, i64, i64);
type PermRow = (String, String, String, String, Option<i64>);
type ProjTuple = (String, String, i64, i64, i64);

macro_rules! tx_exec {
    ($self:expr, $sql:expr $(, $b:expr)*) => {{
        let mut tx = $self.internal_tx().await?;
        let r = sql_exec!(&mut *tx, $sql $(, $b)*)?;
        tx.commit().await?;
        Ok::<_, StoreError>(r.rows_affected())
    }};
}
macro_rules! owned_exec {
    ($self:expr, $o:expr, $sql:expr $(, $b:expr)*) => {{
        let mut tx = $self.owned_tx($o).await?;
        sql_exec!(&mut *tx, $sql $(, $b)*)?;
        tx.commit().await
    }};
}
macro_rules! at_now {
    ($($f:ident -> $at:ident ($($a:ident : $t:ty),*) -> $r:ty;)*) => { $(
        pub async fn $f(&self, $($a: $t),*) -> Res<$r> { self.$at($($a,)* now_millis()).await }
    )* };
}
macro_rules! effort_pref_ops {
    ($list:ident, $get:ident, $ups:ident, $clr:ident, $ty:ty, $dec:ident, ($($k:ident : $kf:literal : $km:literal),+), $sel:literal, $whr:literal, $ins:literal, $del:literal) => {
        pub async fn $list(&self) -> Res<Vec<$ty>> { sql_all!(self.read_pool_checked()?, $sel)?.into_iter().map($dec).collect() }
        pub async fn $get(&self, $($k: &str),+) -> Res<Option<$ty>> { sql_opt!(self.read_pool_checked()?, $whr, $($k),+)?.map($dec).transpose() }
        pub async fn $ups(&self, o: OwnerRunId, $($k: &str),+, e: &str, ts: i64) -> Res<()> {
            chk_prefs(&[$(($kf, $k, $km),)+ ("effort", e, 64)])?;
            owned_exec!(self, o, $ins, $($k),+, e, ts)
        }
        pub async fn $clr(&self, o: OwnerRunId, $($k: &str),+) -> Res<()> {
            chk_prefs(&[$(($kf, $k, $km)),+])?;
            owned_exec!(self, o, $del, $($k),+)
        }
    };
}

dto! {
    struct ClaimRequest { bundle: String, claim_key: String, owner: String, ttl_ms: Option<u64>, metadata: Value }
    #[derive(Default)] struct GuardedAppend { fence: Option<BundleClaim>, expect: Vec<(Sid, EventSeq)>, acquire: Vec<ClaimRequest>, events: Vec<(Sid, Ev)>, release: Vec<BundleClaim>, blobs: Vec<(Sid, String, Vec<u8>)> }
    #[derive(Clone, Debug, PartialEq, Eq)] struct BundleClaim { bundle: String, claim_key: String, owner: String, epoch: u64, expires_at: Option<i64>, metadata: Value, acquired_at: i64, updated_at: i64 }
    #[derive(Clone, Debug, PartialEq, Eq)] struct BundleStateEntry { bundle: String, scope: String, key: String, value: Vec<u8>, version: u64, updated_at: i64 }
    #[derive(Clone, Debug, PartialEq, Eq)] struct SavedPermission { id: String, project_id: String, action: String, resource: String, time_created_ms: Option<i64> }
    #[derive(Clone, Debug, PartialEq, Eq)] struct AgentEffortPreference { agent_id: String, effort: String, updated_at: i64 }
    #[derive(Clone, Debug, PartialEq, Eq)] struct AgentModelPreference { agent: AgentName, provider_id: String, model_id: String }
    #[derive(Clone, Debug, PartialEq, Eq)] struct ModelEffortPreference { provider_id: String, model_id: String, effort: String, updated_at: i64 }
    #[derive(Clone, Debug, PartialEq, Eq)] struct Project { id: Pid, name: String, roots: Vec<String>, created_at_ms: i64, updated_at_ms: i64, archived: bool }
    #[derive(Clone, Debug, PartialEq, Eq)] struct ProjectSummary { project: Project, session_count: u64 }
    #[derive(Clone, Debug, PartialEq, Eq)] struct PendingResume { session: Sid, message: MessageId }
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)] struct InterruptedTurnRecovery { sessions: usize, messages: usize, events: usize }
}

pub type FileBlob = (String, Vec<u8>);
pub const INTERRUPTED_REASON: &str = "interrupted: the process stopped before this turn finished";

// --- Guarded append & bundle claims ---

fn chk_claim(b: &str, k: &str, o: Option<&str>) -> Res<()> {
    for (bad, name) in [
        (b.trim().is_empty(), "bundle identifier"),
        (k.is_empty(), "claim_key"),
        (o.is_some_and(|v| v.trim().is_empty()), "owner"),
    ] {
        if bad {
            return Err(StoreError::BundleClaimData(format!(
                "{name} must not be empty"
            )));
        }
    }
    Ok(())
}
fn exp_ms(now: i64, ttl: Option<u64>) -> Option<i64> {
    ttl.map(|t| now.saturating_add(i64::try_from(t).unwrap_or(i64::MAX)))
}
fn ep_i64(ep: u64) -> Res<i64> {
    if ep == 0 {
        return Err(StoreError::BundleClaimData(
            "claim epoch must be >= 1".into(),
        ));
    }
    i64::try_from(ep).map_err(|_| StoreError::BundleClaimData("claim epoch overflow".into()))
}
fn dec_claim((b, k, o, ep, exp, meta, acq, upd): ClaimRow) -> Res<BundleClaim> {
    let epoch = u64::try_from(ep)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| StoreError::BundleClaimData("invalid claim epoch".into()))?;
    let m = serde_json::from_str(&meta)
        .map_err(|e| StoreError::BundleClaimData(format!("invalid claim metadata JSON: {e}")))?;
    Ok(BundleClaim::new(b, k, o, epoch, exp, m, acq, upd))
}
fn stale_claim(c: &BundleClaim) -> StoreError {
    StoreError::StaleBundleClaim {
        bundle: c.bundle.clone(),
        claim_key: c.claim_key.clone(),
    }
}

async fn acquire_claim_on(
    c: &mut Conn,
    b: &str,
    k: &str,
    o: &str,
    ttl: Option<u64>,
    m: OptVal<'_>,
    now: i64,
) -> Res<BundleClaim> {
    chk_claim(b, k, Some(o))?;
    let mj = m
        .map(serde_json::to_string)
        .transpose()?
        .unwrap_or_else(|| "{}".into());
    let q = "INSERT INTO bundle_claim (bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at, state) VALUES (?, ?, ?, 1, ?, ?, ?, ?, 'active') ON CONFLICT(bundle, claim_key) DO UPDATE SET owner = excluded.owner, epoch = bundle_claim.epoch + 1, expires_at = excluded.expires_at, metadata = excluded.metadata, acquired_at = excluded.acquired_at, updated_at = excluded.updated_at, state = 'active' WHERE (bundle_claim.state = 'released' OR (bundle_claim.expires_at IS NOT NULL AND bundle_claim.expires_at <= ?)) AND bundle_claim.epoch < 9223372036854775807 RETURNING bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at";
    let row: Option<ClaimRow> = sql_opt!(&mut *c, q, b, k, o, exp_ms(now, ttl), mj, now, now, now)?;
    row.map(dec_claim)
        .transpose()?
        .ok_or_else(|| StoreError::BundleClaimConflict {
            bundle: b.into(),
            claim_key: k.into(),
        })
}

async fn release_claim_on(c: &mut Conn, cl: &BundleClaim, now: i64) -> Res<()> {
    chk_claim(&cl.bundle, &cl.claim_key, Some(&cl.owner))?;
    let ep = ep_i64(cl.epoch)?;
    let s1 = "UPDATE bundle_claim SET state = 'released', updated_at = ? WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ? AND state = 'active'";
    if sql_exec!(&mut *c, s1, now, &cl.bundle, &cl.claim_key, &cl.owner, ep)?.rows_affected() == 1 {
        return Ok(());
    }
    let s2 = "SELECT state FROM bundle_claim WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ?";
    let st: Option<String> = sql_sc_opt!(&mut *c, s2, &cl.bundle, &cl.claim_key, &cl.owner, ep)?;
    if st.as_deref() == Some("released") {
        Ok(())
    } else {
        Err(stale_claim(cl))
    }
}

async fn fence_claim_on(c: &mut Conn, cl: &BundleClaim, now: i64) -> Res<()> {
    chk_claim(&cl.bundle, &cl.claim_key, Some(&cl.owner))?;
    let ep = ep_i64(cl.epoch)?;
    let q = "SELECT 1 FROM bundle_claim WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ? AND state = 'active' AND (expires_at IS NULL OR expires_at > ?)";
    let hit: Option<i64> = sql_sc_opt!(&mut *c, q, &cl.bundle, &cl.claim_key, &cl.owner, ep, now)?;
    hit.map(|_| ()).ok_or_else(|| stale_claim(cl))
}

impl SessionStore {
    pub async fn append_guarded(&self, g: GuardedAppend) -> Res<(Vec<Env>, Vec<BundleClaim>)> {
        let now = now_millis();
        self.in_tx(async |tx| {
            if let Some(f) = &g.fence {
                fence_claim_on(tx, f, now).await?;
            }
            for (session, expected) in &g.expect {
                let n: i64 = sql_sc!(
                    &mut **tx,
                    "SELECT COALESCE(MAX(seq), 0) FROM event_log WHERE session_id = ?",
                    session.storage_key()
                )?;
                let actual = n.max(0) as u64;
                if actual != expected.0 {
                    return Err(StoreError::StaleSessionSeq {
                        session: *session,
                        expected: expected.0,
                        actual,
                    });
                }
            }
            let mut acq = Vec::with_capacity(g.acquire.len());
            for r in &g.acquire {
                acq.push(
                    acquire_claim_on(
                        tx,
                        &r.bundle,
                        &r.claim_key,
                        &r.owner,
                        r.ttl_ms,
                        Some(&r.metadata),
                        now,
                    )
                    .await?,
                );
            }
            for (s, h, c) in &g.blobs {
                insert_file_blob(&mut **tx, *s, h, c).await?;
            }
            let mut envs = Vec::with_capacity(g.events.len());
            for (s, ev) in g.events {
                envs.push(append_event_in_transaction(tx, s, ev).await?);
            }
            for c in &g.release {
                release_claim_on(tx, c, now).await?;
            }
            Ok((envs, acq))
        })
        .await
    }

    at_now! {
        acquire_bundle_claim -> acquire_bundle_claim_at(b: &str, k: &str, o: &str, ttl: Option<u64>, m: OptVal<'_>) -> BundleClaim;
        renew_bundle_claim -> renew_bundle_claim_at(c: &BundleClaim, ttl: Option<u64>, m: OptVal<'_>) -> BundleClaim;
        release_bundle_claim -> release_bundle_claim_at(c: &BundleClaim) -> ();
        validate_bundle_claim -> validate_bundle_claim_at(c: &BundleClaim) -> ();
    }

    pub async fn acquire_bundle_claim_at(
        &self,
        b: &str,
        k: &str,
        o: &str,
        ttl: Option<u64>,
        m: OptVal<'_>,
        now: i64,
    ) -> Res<BundleClaim> {
        self.in_tx(async |tx| acquire_claim_on(tx, b, k, o, ttl, m, now).await)
            .await
    }
    pub async fn release_bundle_claim_at(&self, c: &BundleClaim, now: i64) -> Res<()> {
        self.in_tx(async |tx| release_claim_on(tx, c, now).await)
            .await
    }
    pub async fn fence_bundle_claim_in_tx_at(
        tx: &mut Tx<'_>,
        c: &BundleClaim,
        now: i64,
    ) -> Res<()> {
        fence_claim_on(tx, c, now).await
    }

    pub async fn renew_bundle_claim_at(
        &self,
        c: &BundleClaim,
        ttl: Option<u64>,
        m: OptVal<'_>,
        now: i64,
    ) -> Res<BundleClaim> {
        chk_claim(&c.bundle, &c.claim_key, Some(&c.owner))?;
        let (ep, exp, mj) = (
            ep_i64(c.epoch)?,
            exp_ms(now, ttl),
            m.map(serde_json::to_string).transpose()?,
        );
        self.in_tx(async |tx| {
            let q = "UPDATE bundle_claim SET expires_at = ?, metadata = COALESCE(?, metadata), updated_at = ? WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ? AND state = 'active' AND (expires_at IS NULL OR expires_at > ?) RETURNING bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at";
            let row: Option<ClaimRow> = sql_opt!(&mut **tx, q, exp, mj, now, &c.bundle, &c.claim_key, &c.owner, ep, now)?;
            row.map(dec_claim).transpose()?.ok_or_else(|| stale_claim(c))
        }).await
    }
    pub async fn takeover_bundle_claim(
        &self,
        b: &str,
        k: &str,
        new_o: &str,
        o: OwnerRunId,
        ttl: Option<u64>,
        m: OptVal<'_>,
    ) -> Res<(BundleClaim, u64)> {
        chk_claim(b, k, Some(new_o))?;
        let (mj, now, mut tx) = (
            m.map(serde_json::to_string).transpose()?,
            now_millis(),
            self.owned_tx(o).await?,
        );
        let q = "UPDATE bundle_claim SET owner = ?, epoch = epoch + 1, expires_at = ?, metadata = COALESCE(?, metadata), updated_at = ? WHERE bundle = ? AND claim_key = ? AND state = 'active' AND epoch < 9223372036854775807 RETURNING bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at";
        let row: Option<ClaimRow> = sql_opt!(&mut *tx, q, new_o, exp_ms(now, ttl), mj, now, b, k)?;
        let cl =
            row.map(dec_claim)
                .transpose()?
                .ok_or_else(|| StoreError::BundleClaimUnavailable {
                    bundle: b.into(),
                    claim_key: k.into(),
                })?;
        tx.commit().await?;
        Ok((cl.clone(), cl.epoch.saturating_sub(1)))
    }
    pub async fn validate_bundle_claim_at(&self, c: &BundleClaim, now: i64) -> Res<()> {
        let mut conn = self.read_pool_checked()?.acquire().await?;
        fence_claim_on(&mut conn, c, now).await
    }
    pub async fn get_bundle_claim_at(
        &self,
        b: &str,
        k: &str,
        now: i64,
    ) -> Res<Option<BundleClaim>> {
        chk_claim(b, k, None)?;
        let q = "SELECT bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at FROM bundle_claim WHERE bundle = ? AND claim_key = ? AND state = 'active' AND (expires_at IS NULL OR expires_at > ?)";
        sql_opt!(self.read_pool_checked()?, q, b, k, now)?
            .map(dec_claim)
            .transpose()
    }
    pub async fn list_active_bundle_claims_at(&self, b: &str, now: i64) -> Res<Vec<BundleClaim>> {
        chk_claim(b, "_", None)?;
        let q = "SELECT bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at FROM bundle_claim WHERE bundle = ? AND state = 'active' AND (expires_at IS NULL OR expires_at > ?) ORDER BY claim_key";
        sql_all!(self.read_pool_checked()?, q, b, now)?
            .into_iter()
            .map(dec_claim)
            .collect()
    }
}

// --- Bundle state ---

fn chk_bs(b: &str, k: Option<&str>) -> Res<()> {
    if b.trim().is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle identifier must not be empty".into(),
        ));
    }
    if k.is_some_and(str::is_empty) {
        return Err(StoreError::BundleStateData(
            "bundle_state key must not be empty".into(),
        ));
    }
    Ok(())
}
fn dec_bs((b, s, k, v, ver, u): BsRow) -> Res<BundleStateEntry> {
    let version = u64::try_from(ver)
        .ok()
        .filter(|v| *v >= 1)
        .ok_or_else(|| StoreError::BundleStateData("invalid bundle_state version".into()))?;
    Ok(BundleStateEntry::new(b, s, k, v, version, u))
}

impl SessionStore {
    pub async fn get_scoped_bundle_state_entry(
        &self,
        b: &str,
        s: &str,
        k: &str,
    ) -> Res<Option<BundleStateEntry>> {
        chk_bs(b, Some(k))?;
        let (b, s, k) = (b.to_owned(), s.to_owned(), k.to_owned());
        let q = "SELECT bundle, scope, key, value, version, updated_at FROM bundle_state WHERE bundle = ? AND scope = ? AND key = ?";
        self.run_read_bounded("get_scoped_bundle_state_entry", async |c| {
            sql_opt!(c, q, b, s, k)?.map(dec_bs).transpose()
        })
        .await
    }
    pub async fn put_scoped_bundle_state(
        &self,
        b: &str,
        s: &str,
        k: &str,
        v: &[u8],
        expected: Option<u64>,
    ) -> Res<BundleStateEntry> {
        chk_bs(b, Some(k))?;
        let now = now_millis();
        self.in_tx(async |tx| {
            let row: Option<BsRow> = match expected {
                None => sql_opt!(&mut **tx, "INSERT INTO bundle_state (bundle, scope, key, value, version, updated_at) VALUES (?, ?, ?, ?, 1, ?) ON CONFLICT(bundle, scope, key) DO UPDATE SET value = excluded.value, version = bundle_state.version + 1, updated_at = excluded.updated_at RETURNING bundle, scope, key, value, version, updated_at", b, s, k, v, now)?,
                Some(0) => sql_opt!(&mut **tx, "INSERT OR IGNORE INTO bundle_state (bundle, scope, key, value, version, updated_at) VALUES (?, ?, ?, ?, 1, ?) RETURNING bundle, scope, key, value, version, updated_at", b, s, k, v, now)?,
                Some(exp) => {
                    let ei = i64::try_from(exp).map_err(|_| StoreError::BundleStateData("expected_version overflow".into()))?;
                    sql_opt!(&mut **tx, "UPDATE bundle_state SET value = ?, version = version + 1, updated_at = ? WHERE bundle = ? AND scope = ? AND key = ? AND version = ? RETURNING bundle, scope, key, value, version, updated_at", v, now, b, s, k, ei)?
                }
            };
            row.map(dec_bs).transpose()?.ok_or_else(|| StoreError::BundleStateConflict { bundle: b.into(), scope: s.into(), key: k.into() })
        }).await
    }
    pub async fn list_scoped_bundle_state(
        &self,
        b: &str,
        s: &str,
        prefix: Option<&str>,
    ) -> Res<Vec<BundleStateEntry>> {
        chk_bs(b, None)?;
        let (b, s, p) = (
            b.to_owned(),
            s.to_owned(),
            prefix.filter(|p| !p.is_empty()).map(str::to_owned),
        );
        let q = "SELECT bundle, scope, key, value, version, updated_at FROM bundle_state WHERE bundle = ? AND scope = ? AND (? IS NULL OR instr(key, ?) = 1) ORDER BY key";
        self.run_read_bounded("list_scoped_bundle_state", async |c| {
            sql_all!(c, q, b, s, &p, &p)?
                .into_iter()
                .map(dec_bs)
                .collect()
        })
        .await
    }
}

// --- File blobs & saved permissions ---

impl Tx<'_> {
    pub async fn put_file_blob(&mut self, s: Sid, h: &str, c: &[u8]) -> Res<()> {
        insert_file_blob(&mut **self, s, h, c).await
    }
}
pub(crate) async fn insert_file_blob<'a>(
    ex: impl sqlx::Executor<'a, Database = sqlx::Sqlite>,
    s: Sid,
    h: &'a str,
    c: &'a [u8],
) -> Res<()> {
    let q = "INSERT OR IGNORE INTO file_blob (session_id, hash, size, content) VALUES (?, ?, ?, ?)";
    sql_exec!(
        ex,
        q,
        s.storage_key(),
        h,
        i64::try_from(c.len()).unwrap_or(i64::MAX),
        c
    )?;
    Ok(())
}

impl SessionStore {
    pub async fn append_events_with_blobs(
        &self,
        s: Sid,
        b: &[FileBlob],
        evs: Vec<Ev>,
    ) -> Res<Vec<Env>> {
        self.append_events_batch_with_blobs(
            s,
            b.to_vec(),
            evs.into_iter().map(|e| (s, e)).collect(),
        )
        .await
    }
    pub async fn append_events_batch_with_blobs(
        &self,
        s: Sid,
        b: Vec<FileBlob>,
        evs: Vec<(Sid, Ev)>,
    ) -> Res<Vec<Env>> {
        self.append_batch_with_blobs(b.into_iter().map(|(h, c)| (s, h, c)).collect(), evs)
            .await
    }
    pub async fn file_blob_bytes(&self, s: Sid) -> Res<u64> {
        Ok(self.file_blob_inventory(s).await?.values().sum())
    }
    pub async fn remove_saved_permission(&self, id: &str) -> Res<()> {
        tx_exec!(self, "DELETE FROM saved_permission WHERE id = ?", id).map(drop)
    }

    pub async fn put_file_blob(&self, s: Sid, h: &str, c: &[u8]) -> Res<()> {
        if let Some(w) = &self.writer {
            return w
                .submit_append(vec![(s, h.into(), c.to_vec())], Vec::new(), false)
                .await
                .map(drop);
        }
        insert_file_blob(&self.writer_pool, s, h, c).await
    }
    pub(crate) async fn append_batch_with_blobs(
        &self,
        blobs: Vec<(Sid, String, Vec<u8>)>,
        evs: Vec<(Sid, Ev)>,
    ) -> Res<Vec<Env>> {
        if let Some(w) = &self.writer {
            return w.submit_append(blobs, evs, false).await;
        }
        self.in_tx(async |tx| {
            for (s, h, c) in &blobs {
                insert_file_blob(&mut **tx, *s, h, c).await?;
            }
            let mut out = Vec::with_capacity(evs.len());
            for (s, ev) in evs {
                out.push(append_event_in_transaction(tx, s, ev).await?);
            }
            Ok(out)
        })
        .await
    }
    pub async fn file_blob(&self, s: Sid, h: &str) -> Res<Option<Vec<u8>>> {
        if let Some(c) = self.writer.as_deref().and_then(|w| w.queued_blob(s, h)) {
            return Ok(Some(c));
        }
        let q = "SELECT content FROM file_blob WHERE session_id = ? AND hash = ?";
        self.run_read_bounded("file_blob", async |c| {
            Ok(sql_sc_opt!(c, q, s.storage_key(), h)?)
        })
        .await
    }
    pub async fn file_blob_inventory(&self, s: Sid) -> Res<HashMap<String, u64>> {
        let mut sizes = self
            .writer
            .as_deref()
            .map(|w| w.queued_blob_sizes(s))
            .unwrap_or_default();
        self.run_read_bounded("file_blob_inventory", async |c| {
            let rows: Vec<(String, i64)> = sql_all!(
                c,
                "SELECT hash, size FROM file_blob WHERE session_id = ?",
                s.storage_key()
            )?;
            sizes.extend(rows.into_iter().map(|(h, sz)| (h, sz.max(0) as u64)));
            Ok(sizes)
        })
        .await
    }
    pub async fn save_permission(&self, e: &SavedPermission) -> Res<()> {
        let q = "INSERT OR IGNORE INTO saved_permission (id, project_id, action, resource, time_created) VALUES (?, ?, ?, ?, ?)";
        tx_exec!(
            self,
            q,
            &e.id,
            &e.project_id,
            &e.action,
            &e.resource,
            e.time_created_ms.unwrap_or_else(now_millis)
        )
        .map(drop)
    }
    pub async fn list_saved_permissions(&self, pid: Option<&str>) -> Res<Vec<SavedPermission>> {
        let q = "SELECT id, project_id, action, resource, time_created FROM saved_permission WHERE (? IS NULL OR project_id = ?) ORDER BY id";
        let rows: Vec<PermRow> = sql_all!(self.read_pool_checked()?, q, pid, pid)?;
        Ok(rows
            .into_iter()
            .map(|(a, b, c, d, e)| SavedPermission::new(a, b, c, d, e))
            .collect())
    }
    pub async fn saved_permission(&self, id: &str) -> Res<Option<SavedPermission>> {
        let q = "SELECT id, project_id, action, resource, time_created FROM saved_permission WHERE id = ?";
        let row: Option<PermRow> = sql_opt!(self.read_pool_checked()?, q, id)?;
        Ok(row.map(|(a, b, c, d, e)| SavedPermission::new(a, b, c, d, e)))
    }
}

// --- Model & effort preferences ---

fn chk_prefs(checks: &[(&'static str, &str, usize)]) -> Res<()> {
    for &(field, v, max) in checks {
        if v.trim().is_empty() || v.chars().count() > max {
            return Err(StoreError::InvalidPreferenceData {
                field,
                detail: format!("must be non-empty and <= {max} chars"),
            });
        }
    }
    Ok(())
}
fn dec_ae((a, e, u): (String, String, i64)) -> Res<AgentEffortPreference> {
    chk_prefs(&[("agent_id", &a, 1024), ("effort", &e, 64)])?;
    Ok(AgentEffortPreference::new(a, e, u))
}
fn dec_am((a, p, m): (String, String, String)) -> Res<AgentModelPreference> {
    chk_prefs(&[
        ("agent_id", &a, 1024),
        ("provider_id", &p, 1024),
        ("model_id", &m, 4096),
    ])?;
    Ok(AgentModelPreference::new(AgentName::new(a), p, m))
}
fn dec_me((p, m, e, u): (String, String, String, i64)) -> Res<ModelEffortPreference> {
    chk_prefs(&[
        ("provider_id", &p, 1024),
        ("model_id", &m, 4096),
        ("effort", &e, 64),
    ])?;
    Ok(ModelEffortPreference::new(p, m, e, u))
}

impl SessionStore {
    effort_pref_ops!(
        list_agent_effort_preferences, get_agent_effort_preference, upsert_agent_effort_preference, clear_agent_effort_preference,
        AgentEffortPreference, dec_ae, (a: "agent_id": 1024),
        "SELECT agent_id, effort, updated_at FROM agent_effort_preference ORDER BY agent_id",
        "SELECT agent_id, effort, updated_at FROM agent_effort_preference WHERE agent_id = ?",
        "INSERT INTO agent_effort_preference (agent_id, effort, updated_at) VALUES (?, ?, ?) ON CONFLICT(agent_id) DO UPDATE SET effort = excluded.effort, updated_at = excluded.updated_at",
        "DELETE FROM agent_effort_preference WHERE agent_id = ?"
    );
    effort_pref_ops!(
        list_model_effort_preferences, get_model_effort_preference, upsert_model_effort_preference, clear_model_effort_preference,
        ModelEffortPreference, dec_me, (p: "provider_id": 1024, m: "model_id": 4096),
        "SELECT provider_id, model_id, effort, updated_at FROM model_effort_preference ORDER BY provider_id, model_id",
        "SELECT provider_id, model_id, effort, updated_at FROM model_effort_preference WHERE provider_id = ? AND model_id = ?",
        "INSERT INTO model_effort_preference (provider_id, model_id, effort, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT(provider_id, model_id) DO UPDATE SET effort = excluded.effort, updated_at = excluded.updated_at",
        "DELETE FROM model_effort_preference WHERE provider_id = ? AND model_id = ?"
    );
    pub async fn list_agent_model_preferences(&self) -> Res<Vec<AgentModelPreference>> {
        let q =
            "SELECT agent_id, provider_id, model_id FROM agent_model_preference ORDER BY agent_id";
        sql_all!(self.read_pool_checked()?, q)?
            .into_iter()
            .map(dec_am)
            .collect()
    }
    pub async fn upsert_agent_model_preference(
        &self,
        o: OwnerRunId,
        e: &AgentModelPreference,
    ) -> Res<()> {
        chk_prefs(&[
            ("agent_id", e.agent.as_str(), 1024),
            ("provider_id", &e.provider_id, 1024),
            ("model_id", &e.model_id, 4096),
        ])?;
        let q = "INSERT INTO agent_model_preference (agent_id, provider_id, model_id) VALUES (?, ?, ?) ON CONFLICT(agent_id) DO UPDATE SET provider_id = excluded.provider_id, model_id = excluded.model_id";
        owned_exec!(self, o, q, e.agent.as_str(), &e.provider_id, &e.model_id)
    }
    pub async fn remove_agent_model_preference(&self, o: OwnerRunId, a: &AgentName) -> Res<()> {
        chk_prefs(&[("agent_id", a.as_str(), 1024)])?;
        owned_exec!(
            self,
            o,
            "DELETE FROM agent_model_preference WHERE agent_id = ?",
            a.as_str()
        )
    }
}

// --- Projects ---

pub fn normalize_project_path(path: &str) -> Res<String> {
    let raw = Path::new(path);
    if !raw.is_absolute() {
        return Err(StoreError::ProjectRootNotAbsolute { path: path.into() });
    }
    let mut norm = PathBuf::new();
    for c in raw.components() {
        match c {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => norm.push(c),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(StoreError::ProjectRootInvalid {
                    path: path.into(),
                    reason: "a `..` component is not allowed",
                });
            }
        }
    }
    norm.to_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::ProjectRootInvalid {
            path: path.into(),
            reason: "not valid UTF-8",
        })
}
fn norm_roots(roots: &[String]) -> Res<Vec<String>> {
    let mut out = Vec::with_capacity(roots.len());
    for r in roots {
        let r = normalize_project_path(r)?;
        if !out.contains(&r) {
            out.push(r);
        }
    }
    if out.is_empty() {
        Err(StoreError::ProjectRootsEmpty)
    } else {
        Ok(out)
    }
}
fn val_name(name: &str) -> Res<String> {
    let n = name.trim();
    if n.is_empty() {
        Err(StoreError::ProjectNameEmpty)
    } else {
        Ok(n.into())
    }
}
fn parse_pid(raw: &str) -> Res<Pid> {
    Pid::from_str(raw).map_err(|e| StoreError::ProjectData(format!("id {raw:?}: {e}")))
}
fn mk_proj((id, name, c, u, a): ProjTuple, roots: Vec<String>) -> Res<Project> {
    Ok(Project::new(parse_pid(&id)?, name, roots, c, u, a != 0))
}
async fn insert_roots(tx: &mut Tx<'_>, id: Pid, roots: &[String]) -> Res<()> {
    let k = id.to_string();
    for (ord, r) in roots.iter().enumerate() {
        sql_exec!(
            &mut **tx,
            "INSERT INTO project_root (project_id, path, ord) VALUES (?, ?, ?)",
            &k,
            r,
            ord as i64
        )?;
    }
    Ok(())
}
async fn insert_project(tx: &mut Tx<'_>, name: String, roots: Vec<String>) -> Res<Project> {
    let (id, now) = (Pid::new(), now_millis());
    sql_exec!(
        &mut **tx,
        "INSERT INTO project (id, name, created_at, updated_at, archived) VALUES (?, ?, ?, ?, 0)",
        id.to_string(),
        &name,
        now,
        now
    )?;
    insert_roots(tx, id, &roots).await?;
    Ok(Project::new(id, name, roots, now, now, false))
}
async fn load_project(conn: &mut Conn, id: Pid) -> Res<Option<Project>> {
    let k = id.to_string();
    let Some(row) = sql_opt!(
        &mut *conn,
        "SELECT id, name, created_at, updated_at, archived FROM project WHERE id = ?",
        &k
    )?
    else {
        return Ok(None);
    };
    let roots: Vec<String> = sql_sc_all!(
        &mut *conn,
        "SELECT path FROM project_root WHERE project_id = ? ORDER BY ord",
        &k
    )?;
    mk_proj(row, roots).map(Some)
}

impl SessionStore {
    pub async fn create_project(&self, name: &str, roots: &[String]) -> Res<Project> {
        let (name, roots) = (val_name(name)?, norm_roots(roots)?);
        self.in_tx(async |tx| insert_project(tx, name, roots).await)
            .await
    }
    pub async fn get_project(&self, id: Pid) -> Res<Option<Project>> {
        let mut c = self.read_pool_checked()?.acquire().await?;
        load_project(&mut c, id).await
    }
    pub async fn list_projects(&self) -> Res<Vec<ProjectSummary>> {
        let pool = self.read_pool_checked()?;
        let s1 = "SELECT p.id, p.name, p.created_at, p.updated_at, p.archived, (SELECT count(*) FROM session s WHERE s.project_id = p.id AND s.parent_id IS NULL) FROM project p WHERE p.archived = 0 ORDER BY p.updated_at DESC, p.id DESC";
        let s2 = "SELECT r.project_id, r.path FROM project_root r JOIN project p ON p.id = r.project_id WHERE p.archived = 0 ORDER BY r.project_id, r.ord";
        let rows: Vec<(String, String, i64, i64, i64, i64)> = sql_all!(pool, s1)?;
        let mut roots: HashMap<String, Vec<String>> = HashMap::new();
        for (pid, path) in sql_all!(pool, s2)? as Vec<(String, String)> {
            roots.entry(pid).or_default().push(path);
        }
        rows.into_iter()
            .map(|(id, name, c, u, a, n)| {
                let pr = roots.remove(&id).unwrap_or_default();
                Ok(ProjectSummary::new(
                    mk_proj((id, name, c, u, a), pr)?,
                    n.max(0) as u64,
                ))
            })
            .collect()
    }
    pub async fn update_project(
        &self,
        id: Pid,
        name: Option<&str>,
        roots: Option<&[String]>,
    ) -> Res<Project> {
        let (name, roots, k) = (
            name.map(val_name).transpose()?,
            roots.map(norm_roots).transpose()?,
            id.to_string(),
        );
        self.in_tx(async |tx| {
            if name.is_some() || roots.is_some() {
                let q = "UPDATE project SET name = coalesce(?, name), updated_at = max(?, updated_at + 1) WHERE id = ?";
                if sql_exec!(&mut **tx, q, &name, now_millis(), &k)?.rows_affected() == 0 {
                    return Err(StoreError::ProjectNotFound { project: id });
                }
            }
            if let Some(roots) = &roots {
                sql_exec!(&mut **tx, "DELETE FROM project_root WHERE project_id = ?", &k)?;
                insert_roots(tx, id, roots).await?;
            }
            load_project(tx, id).await?.ok_or(StoreError::ProjectNotFound { project: id })
        }).await
    }
    pub async fn project_session_count(&self, id: Pid) -> Res<u64> {
        let n: i64 = sql_sc!(
            self.read_pool_checked()?,
            "SELECT count(*) FROM session WHERE project_id = ? AND parent_id IS NULL",
            id.to_string()
        )?;
        Ok(n.max(0) as u64)
    }
    pub async fn delete_project(&self, id: Pid) -> Res<bool> {
        let k = id.to_string();
        let keys: Vec<Vec<u8>> = sql_sc_all!(
            self.read_pool_checked()?,
            "SELECT id FROM session WHERE project_id = ? AND parent_id IS NULL",
            &k
        )?;
        let mut live = 0u64;
        for key in keys {
            if !self
                .with_projection(decode_session_key(&key)?, |p| p.session.is_archived())
                .await?
            {
                live += 1;
            }
        }
        if live > 0 {
            return Err(StoreError::ProjectInUse {
                project: id,
                sessions: live,
            });
        }
        self.in_tx(async |tx| {
            let del = sql_exec!(&mut **tx, "DELETE FROM project WHERE id = ?", &k)?;
            sql_exec!(
                &mut **tx,
                "DELETE FROM saved_permission WHERE project_id = ?",
                &k
            )?;
            Ok(del.rows_affected() > 0)
        })
        .await
    }
    pub async fn ensure_project_for_path(&self, path: &str) -> Res<(Project, bool)> {
        let path = normalize_project_path(path.trim())?;
        self.in_tx(async |tx| {
            let target = Path::new(&path);
            let q = "SELECT r.project_id, r.path, p.updated_at FROM project_root r JOIN project p ON p.id = r.project_id WHERE p.archived = 0";
            let rows: Vec<(String, String, i64)> = sql_all!(&mut **tx, q)?;
            let best = rows.into_iter().filter_map(|(pid, rs, u)| {
                let root = Path::new(&rs);
                target.starts_with(root).then_some((root.components().count(), u, pid))
            }).max();
            if let Some((_, _, pid)) = best && let Some(p) = load_project(tx, parse_pid(&pid)?).await? {
                return Ok((p, false));
            }
            let name = target.file_name().and_then(|n| n.to_str()).map_or_else(|| path.clone(), str::to_owned);
            Ok((insert_project(tx, name, vec![path]).await?, true))
        }).await
    }
}

// --- Pending resume & crash recovery ---

const RECOVERY_SESSIONS: &str = r#"SELECT session_id FROM open_assistant_message UNION
    SELECT g.session_id FROM event_log g INDEXED BY idx_event_log_temporary_grant_issue
    WHERE g.seq > 0 AND g.payload GLOB '{"type":"permission_grant_issued",*' AND json_extract(g.payload, '$.grant.scope') IN ('call', 'step', 'turn')
      AND NOT EXISTS (SELECT 1 FROM event_log t INDEXED BY idx_event_log_permission_grant_end
        WHERE t.session_id = g.session_id AND t.seq > g.seq
          AND ((t.payload GLOB '{"type":"message_finished",*' AND json_extract(t.payload, '$.role') = 'assistant') OR t.payload GLOB '{"type":"permission_grant_revoked",*')
          AND (t.payload GLOB '{"type":"message_finished",*' OR json_extract(t.payload, '$.grant.id') = json_extract(g.payload, '$.grant.id')))"#;

impl SessionStore {
    pub async fn list_pending_resumes(&self) -> Res<Vec<PendingResume>> {
        let rows: Vec<(Vec<u8>, String)> = sql_all!(
            self.read_pool_checked()?,
            "SELECT session_id, message_id FROM pending_resume ORDER BY created_at, session_id"
        )?;
        rows.into_iter()
            .map(|(k, m)| {
                Ok(PendingResume::new(
                    decode_session_key(&k)?,
                    m.parse().map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                ))
            })
            .collect()
    }

    pub async fn take_restart_resume_with_suffix(
        &self,
        session: Sid,
        owner: OwnerRunId,
        suffix: Option<&str>,
    ) -> Res<Option<(MessageId, Vec<Env>)>> {
        self.require_runtime_owner(owner)?;
        let sk = session.storage_key();
        self.in_tx(async |tx| {
            let Some((int_id, praw)): Option<(String, Option<Vec<u8>>)> =
                sql_opt!(&mut **tx, "SELECT message_id, prompt_message_id FROM pending_resume WHERE session_id = ?", &sk)?
            else {
                return Ok(None);
            };
            let proj = replay_projection(&self.projections, tx, session).await?;
            let injected = praw.map(|b| uuid::Uuid::from_slice(&b).map(MessageId::from_uuid).map_err(|e| sqlx::Error::Decode(Box::new(e)))).transpose()?;
            let ok = proj.session.id.is_some() && proj.session.parent.is_none() && !proj.session.is_archived()
                && injected.is_none_or(|id| proj.session.messages.iter().any(|m| m.id == id));
            let Some(interrupted) = proj.session.messages.iter().find(|m| m.id.to_string() == int_id).filter(|_| ok) else {
                sql_exec!(&mut **tx, "DELETE FROM pending_resume WHERE session_id = ?", &sk)?;
                return Ok(None);
            };
            if let Some(prompt) = injected {
                return Ok(Some((prompt, Vec::new())));
            }
            let unfin: Vec<_> = interrupted.parts.iter().filter_map(|p| match p {
                PartProjection::Tool { call, name, state, .. } if !matches!(state, ToolPartState::Completed { .. }) => Some(format!("- {name} (call {call})")),
                _ => None,
            }).collect();
            let tools = if unfin.is_empty() { "None.".into() } else { unfin.join("\n") };
            let mut delta = format!(
                "Your previous turn was interrupted by a restart.\n\nTool calls that did not complete successfully:\n{tools}\n\n\
                 Unanswered permission and question requests were cancelled. Unfinished calls are not \
                 successes; side effects may have happened before interruption. Review the existing \
                 transcript and decide what to redo, then continue the task."
            );
            if let Some(ex) = suffix.filter(|s| !s.is_empty()) {
                delta.push_str(ex);
            }
            let (message, part) = (MessageId::new(), PartId::new());
            let events = [
                Ev::MessageStarted { session, message, role: Role::User, agent: None, model: None },
                Ev::TextStart { session, message, part },
                Ev::TextDelta { session, message, part, delta },
                Ev::TextEnd { session, message, part },
                Ev::MessageFinished { session, message, role: Role::User, finish: FinishReason::Stop, tokens: None, cause: None },
            ];
            let mut envs = Vec::with_capacity(events.len());
            for ev in events {
                envs.push(append_event_in_transaction(tx, session, ev).await?);
            }
            sql_exec!(&mut **tx, "UPDATE pending_resume SET prompt_message_id = ? WHERE session_id = ?", message.as_uuid().as_bytes().as_slice(), &sk)?;
            Ok(Some((message, envs)))
        }).await
    }

    pub async fn recover_interrupted_turns(
        &self,
        owner: OwnerRunId,
    ) -> Res<InterruptedTurnRecovery> {
        self.require_runtime_owner(owner)?;
        let keys: Vec<Vec<u8>> = sql_sc_all!(self.read_pool_checked()?, RECOVERY_SESSIONS)?;
        let mut rep = InterruptedTurnRecovery::default();
        for key in keys {
            let envs = self
                .close_open_turns(
                    decode_session_key(&key)?,
                    FinishCause::Interrupted,
                    INTERRUPTED_REASON,
                )
                .await?;
            let msgs = envs
                .iter()
                .filter(|e| matches!(e.event, Ev::MessageFinished { .. }))
                .count();
            if msgs > 0 {
                rep.sessions += 1;
                rep.messages += msgs;
            }
            rep.events += envs.len();
        }
        Ok(rep)
    }

    pub async fn close_open_turns(
        &self,
        session: Sid,
        cause: FinishCause,
        reason: &str,
    ) -> Res<Vec<Env>> {
        self.warm_projection(session).await?;
        self.in_tx(async |tx| {
            let proj = replay_projection(&self.projections, tx, session).await?;
            let code = if cause == FinishCause::Interrupted {
                "INTERRUPTED"
            } else {
                "CANCELLED"
            };
            let open: Vec<_> = proj
                .session
                .messages
                .iter()
                .filter(|m| m.role == Role::Assistant && m.finish.is_none())
                .collect();
            let events: Vec<Ev> = if !open.is_empty() {
                let mut out = Vec::new();
                for m in open {
                    for p in &m.parts {
                        if let PartProjection::Tool {
                            id,
                            call,
                            state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                            ..
                        } = p
                        {
                            out.push(Ev::ToolError {
                                session,
                                message: m.id,
                                part: *id,
                                call: *call,
                                message_text: reason.into(),
                                value: Some(serde_json::json!({ "code": code })),
                                authorization: None,
                            });
                        }
                    }
                    out.push(Ev::MessageFinished {
                        session,
                        message: m.id,
                        role: Role::Assistant,
                        finish: FinishReason::Cancelled,
                        tokens: None,
                        cause: Some(cause),
                    });
                }
                out
            } else if cause == FinishCause::Interrupted {
                proj.session
                    .active_grants
                    .values()
                    .filter(|g| {
                        matches!(
                            g.scope,
                            PermissionGrantScope::Call
                                | PermissionGrantScope::Step
                                | PermissionGrantScope::Turn
                        )
                    })
                    .cloned()
                    .map(|grant| Ev::PermissionGrantRevoked {
                        session,
                        grant,
                        reason: PermissionRevocation::Expired,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut envs = Vec::with_capacity(events.len());
            for ev in events {
                envs.push(append_event_in_transaction(tx, session, ev).await?);
            }
            sql_exec!(
                &mut **tx,
                "DELETE FROM open_assistant_message WHERE session_id = ?",
                session.storage_key()
            )?;
            Ok(envs)
        })
        .await
    }
}
