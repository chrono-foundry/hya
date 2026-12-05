//! Bounded LRU projection cache, stateful bundle reducers, and durable snapshots.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{
    Arc, Mutex, OnceLock, PoisonError, RwLock,
    atomic::{AtomicU64, Ordering},
};

use hashlink::LinkedHashMap;
use hya_native_v3_wire::domain::{
    Envelope, Event, MessageId, PROJECTION_REDUCER_VERSION, PartId, PartProjection, Projection,
    SessionId, ToolPartState,
};
use serde_json::value::RawValue as RawJson;
use sqlx::SqliteConnection;

use crate::store::{Res, StoreError, decode_env, mlock};

pub const DEFAULT_PROJECTION_CACHE_BYTES: usize = 1_610_612_736;
pub const STATEFUL_REDUCER_BATCH_EVENTS: usize = 32;

type Sid = SessionId;
type Env = Envelope;
type Conn = SqliteConnection;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateHandle(pub u64);

dto! {
    #[derive(Clone, Copy, Debug)] struct ReducerState { handle: StateHandle, retained_bytes: usize }
    struct ReducerBatch { state: ReducerState, dirty: bool, tool_output_overrides: Vec<(PartId, String)> }
}

pub trait StatefulReducer: Send + Sync {
    fn bundle_id(&self) -> &str;
    fn schema_version(&self) -> u32;
    fn observed_bundles(&self) -> &[String];
    fn create_initial(&self, session: Sid) -> Res<ReducerState>;
    fn restore_snapshot(&self, session: Sid, seq: u64, json: &[u8]) -> Res<ReducerState>;
    fn apply_batch(&self, base: StateHandle, events: &[&Env]) -> Res<ReducerBatch>;
    fn snapshot(&self, handle: StateHandle) -> Res<Arc<RawJson>>;
    fn release_states(&self, handles: &[StateHandle]);
}

#[derive(Default)]
pub(crate) struct Registry {
    by_owner: BTreeMap<String, Arc<dyn StatefulReducer>>,
    routes: BTreeMap<String, Vec<Arc<dyn StatefulReducer>>>,
}
impl Registry {
    fn new(reducers: Vec<Arc<dyn StatefulReducer>>) -> Res<Self> {
        let mut reg = Self::default();
        for r in reducers {
            let o = r.bundle_id();
            if o.is_empty() || reg.by_owner.contains_key(o) {
                return Err(StoreError::Reducer(format!(
                    "invalid or duplicate reducer {o:?}"
                )));
            }
            reg.by_owner.insert(o.to_owned(), r);
        }
        for (o, r) in &reg.by_owner {
            reg.routes.insert(o.clone(), vec![Arc::clone(r)]);
            for obs in r.observed_bundles().iter().collect::<BTreeSet<_>>() {
                if obs != o {
                    reg.routes
                        .entry(obs.clone())
                        .or_default()
                        .push(Arc::clone(r));
                }
            }
        }
        Ok(reg)
    }
    pub(crate) fn signature(&self) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        for (b, r) in &self.by_owner {
            let obs: BTreeSet<_> = r.observed_bundles().iter().collect();
            let _ = write!(s, "\nv3:{b:?}@{}:{obs:?}", r.schema_version());
        }
        s
    }
    fn route<'a>(&self, ev: &'a Env) -> Option<(&'a str, &[Arc<dyn StatefulReducer>])> {
        let Event::Extension { bundle, .. } = &ev.event else {
            return None;
        };
        self.routes
            .get(bundle)
            .map(|r| (bundle.as_str(), r.as_slice()))
    }
}

struct Lease(Arc<dyn StatefulReducer>, StateHandle);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.release_states(&[self.1]);
    }
}

#[derive(Clone)]
struct Gen {
    lease: Arc<Lease>,
    retained: usize,
    snap: Arc<OnceLock<Res<Arc<RawJson>>>>,
}
impl Gen {
    fn new(r: &Arc<dyn StatefulReducer>, st: ReducerState) -> Self {
        Self {
            lease: Arc::new(Lease(Arc::clone(r), st.handle)),
            retained: st.retained_bytes,
            snap: Arc::default(),
        }
    }
    fn snap(&self) -> Res<&Arc<RawJson>> {
        self.snap
            .get_or_init(|| self.lease.0.snapshot(self.lease.1))
            .as_ref()
            .map_err(Clone::clone)
    }
}

pub(crate) struct Sidecar {
    states: BTreeMap<String, Gen>,
    view: OnceLock<Res<(Arc<Projection>, usize)>>,
}
impl Sidecar {
    fn from_map(states: BTreeMap<String, Gen>) -> Option<Arc<Self>> {
        (!states.is_empty()).then(|| {
            Arc::new(Self {
                states,
                view: OnceLock::new(),
            })
        })
    }
    fn restore(reg: &Registry, s: Sid, proj: &mut Projection) -> Res<Option<Arc<Self>>> {
        let mut states = BTreeMap::new();
        for (o, r) in &reg.by_owner {
            if let Some(val) = proj.extensions.remove(o) {
                let raw: Arc<RawJson> = serde_json::value::to_raw_value(&val)?.into();
                let g = Gen::new(
                    r,
                    r.restore_snapshot(s, proj.last_seq, raw.get().as_bytes())?,
                );
                let _ = g.snap.set(Ok(raw));
                states.insert(o.clone(), g);
            }
        }
        Ok(Self::from_map(states))
    }
    fn view(&self, proj: &Arc<Projection>) -> Res<Arc<Projection>> {
        let r = self.view.get_or_init(|| {
            let mut v = Projection::clone(proj);
            for (o, g) in &self.states {
                v.restore_extension_snapshot(o, g.snap()?.as_ref())?;
            }
            let b = estimate_bytes(&v);
            Ok((Arc::new(v), b))
        });
        r.as_ref().map(|(v, _)| Arc::clone(v)).map_err(Clone::clone)
    }
    fn bytes(&self) -> usize {
        let sl = |g: &Gen| {
            g.snap
                .get()
                .and_then(|r| r.as_ref().ok())
                .map_or(0, |j| j.get().len())
        };
        let sb: usize = self.states.values().map(|g| g.retained + sl(g)).sum();
        sb + self
            .view
            .get()
            .and_then(|r| r.as_ref().ok())
            .map_or(0, |(_, b)| *b)
    }
}

#[derive(Clone, Copy)]
pub enum TranscriptChange {
    Part(MessageId, PartId),
    PartDeleted(MessageId, PartId),
    Files(MessageId),
    Extension,
}
impl TranscriptChange {
    pub fn from_event(ev: &Event) -> Option<Self> {
        match ev {
            Event::TextStart { message, part, .. }
            | Event::TextDelta { message, part, .. }
            | Event::TextReplace { message, part, .. }
            | Event::ReasoningStart { message, part, .. }
            | Event::ReasoningDelta { message, part, .. }
            | Event::ReasoningEnd { message, part, .. }
            | Event::ReasoningReplace { message, part, .. }
            | Event::ToolInputStart { message, part, .. }
            | Event::ToolCallRequested { message, part, .. }
            | Event::ToolResult { message, part, .. }
            | Event::ToolError { message, part, .. }
            | Event::ToolPartUpdated { message, part, .. } => Some(Self::Part(*message, *part)),
            Event::PartDeleted { message, part, .. } => Some(Self::PartDeleted(*message, *part)),
            Event::UserPromptContextRecorded { message, .. } => Some(Self::Files(*message)),
            Event::Extension { .. } => Some(Self::Extension),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Journal {
    base: u64,
    tip: u64,
    changes: Vec<(u64, TranscriptChange)>,
}
impl Journal {
    fn at(seq: u64) -> Self {
        Self {
            base: seq,
            tip: seq,
            changes: Vec::new(),
        }
    }
    fn record(&mut self, from: u64, to: u64, ev: &Event) {
        if self.tip != from {
            self.changes.clear();
            self.base = from;
        }
        self.tip = to;
        if let Some(c) = TranscriptChange::from_event(ev) {
            self.changes.push((to, c));
        }
    }
}

#[must_use = "transcript changes are tracked only while the cursor is held"]
pub struct TranscriptChanges {
    cache: Arc<ProjectionCache>,
    session: Sid,
    epoch: u64,
}
impl TranscriptChanges {
    pub fn take(&mut self, after: u64, through: u64) -> Option<Vec<TranscriptChange>> {
        let mut st = mlock(&self.cache.state);
        let j = st.journals.get_mut(&self.session)?;
        let ep = self.cache.epoch.load(Ordering::Acquire);
        let same = std::mem::replace(&mut self.epoch, ep) == ep;
        if same && after == through {
            return Some(Vec::new());
        }
        let ok = same && j.base <= after && after < through && through <= j.tip;
        let end = j.changes.partition_point(|(s, _)| *s <= through);
        let drained = j.changes.drain(..end);
        ok.then(|| {
            j.base = through;
            drained
                .filter_map(|(s, c)| (s > after).then_some(c))
                .collect()
        })
    }
}
impl Drop for TranscriptChanges {
    fn drop(&mut self) {
        mlock(&self.cache.state).journals.remove(&self.session);
    }
}

pub struct ProjectionPinGuard {
    cache: Arc<ProjectionCache>,
    session: Sid,
}
impl Drop for ProjectionPinGuard {
    fn drop(&mut self) {
        let mut st = mlock(&self.cache.state);
        if let Some((cnt, b)) = st.pins.get_mut(&self.session) {
            *cnt -= 1;
            if *cnt == 0 {
                let bytes = *b;
                st.pins.remove(&self.session);
                st.pinned_bytes = st.pinned_bytes.saturating_sub(bytes);
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Base {
    pub(crate) projection: Arc<Projection>,
    pub(crate) sidecar: Option<Arc<Sidecar>>,
    pub(crate) persisted_seq: u64,
    pub(crate) unpersisted: u64,
    pub(crate) bytes: usize,
}
impl Base {
    pub(crate) fn render(&self) -> Res<Arc<Projection>> {
        match &self.sidecar {
            Some(sc) => sc.view(&self.projection),
            None => Ok(Arc::clone(&self.projection)),
        }
    }
}

#[derive(Default)]
pub(crate) struct CacheState {
    pub(crate) map: LinkedHashMap<Sid, Base>,
    pins: HashMap<Sid, (usize, usize)>,
    journals: HashMap<Sid, Journal>,
    pub(crate) bytes: usize,
    pub(crate) pinned_bytes: usize,
    pub(crate) budget: usize,
}
impl CacheState {
    fn set_pinned(&mut self, s: Sid, b: usize) {
        if let Some((_, prev)) = self.pins.get_mut(&s) {
            self.pinned_bytes = self.pinned_bytes.saturating_sub(*prev).saturating_add(b);
            *prev = b;
        }
    }
    fn remove(&mut self, s: Sid) {
        if let Some(old) = self.map.remove(&s) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }
    pub(crate) fn evict(&mut self) {
        while self.bytes > self.budget {
            let v = self.map.keys().find(|k| !self.pins.contains_key(*k));
            let Some(k) = v.or_else(|| self.map.keys().next()).copied() else {
                break;
            };
            self.remove(k);
        }
    }
}

pub(crate) struct ProjectionCache {
    pub(crate) state: Mutex<CacheState>,
    pub(crate) epoch: AtomicU64,
    stateful: RwLock<Arc<Registry>>,
    pub(crate) snap_interval: AtomicU64,
}
impl ProjectionCache {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(CacheState {
                budget: DEFAULT_PROJECTION_CACHE_BYTES,
                ..CacheState::default()
            }),
            epoch: AtomicU64::new(0),
            stateful: RwLock::new(Arc::default()),
            snap_interval: AtomicU64::new(1_024),
        }
    }
    pub(crate) fn stateful(&self) -> Arc<Registry> {
        Arc::clone(&self.stateful.read().unwrap_or_else(PoisonError::into_inner))
    }
    pub(crate) fn get(&self, s: Sid) -> Option<Base> {
        mlock(&self.state).map.to_back(&s).cloned()
    }

    pub(crate) fn set_stateful_reducers(&self, reducers: Vec<Arc<dyn StatefulReducer>>) -> Res<()> {
        let reg = Arc::new(Registry::new(reducers)?);
        let mut st = mlock(&self.state);
        *self
            .stateful
            .write()
            .unwrap_or_else(PoisonError::into_inner) = reg;
        self.epoch.fetch_add(1, Ordering::AcqRel);
        st.map.clear();
        st.bytes = 0;
        st.pins.values_mut().for_each(|(_, b)| *b = 0);
        st.pinned_bytes = 0;
        Ok(())
    }
    pub(crate) fn pin(self: &Arc<Self>, s: Sid) -> ProjectionPinGuard {
        let mut st = mlock(&self.state);
        let known = st.map.get(&s).map_or(0, |e| e.bytes);
        let p = st.pins.entry(s).or_insert((0, 0));
        p.0 += 1;
        if p.0 == 1 && known > 0 {
            p.1 = known;
            st.pinned_bytes = st.pinned_bytes.saturating_add(known);
        }
        ProjectionPinGuard {
            cache: Arc::clone(self),
            session: s,
        }
    }
    pub(crate) fn track(self: &Arc<Self>, s: Sid) -> TranscriptChanges {
        let mut st = mlock(&self.state);
        let seq = st.map.get(&s).map_or(0, |e| e.projection.last_seq);
        st.journals.insert(s, Journal::at(seq));
        TranscriptChanges {
            cache: Arc::clone(self),
            session: s,
            epoch: self.epoch.load(Ordering::Acquire),
        }
    }
    pub(crate) fn remove_all(&self, sessions: impl IntoIterator<Item = Sid>) {
        let mut st = mlock(&self.state);
        for s in sessions {
            st.remove(s);
            st.set_pinned(s, 0);
        }
    }
    pub(crate) fn apply_tail_and_store(
        &self,
        s: Sid,
        mut base: Base,
        rebuilt: bool,
        (tail, extra): (&[Env], &[Env]),
        (reg, ep): (&Registry, u64),
    ) -> Res<Base> {
        let mut journal = None;
        if !tail.is_empty() || !extra.is_empty() {
            {
                let mut st = mlock(&self.state);
                if !rebuilt && st.journals.contains_key(&s) {
                    journal = Some(Journal::at(base.projection.last_seq));
                }
                let same = st
                    .map
                    .get(&s)
                    .is_some_and(|e| Arc::ptr_eq(&e.projection, &base.projection));
                if Arc::strong_count(&base.projection) == 2
                    && self.epoch.load(Ordering::Acquire) == ep
                    && same
                {
                    st.remove(s);
                }
            }
            base.unpersisted += apply_tail(
                s,
                &mut base,
                reg,
                tail.iter().chain(extra),
                journal.as_mut(),
            )?;
        }
        base.bytes =
            estimate_bytes(&base.projection) + base.sidecar.as_deref().map_or(0, Sidecar::bytes);
        let mut st = mlock(&self.state);
        if self.epoch.load(Ordering::Acquire) != ep {
            return Ok(base);
        }
        if base.projection.last_seq == 0 {
            st.remove(s);
            st.set_pinned(s, 0);
            return Ok(base);
        }
        if let Some(cur) = st.map.get(&s)
            && cur.projection.last_seq >= base.projection.last_seq
        {
            return Ok(cur.clone());
        }
        if let Some(j) = st.journals.get_mut(&s) {
            if let Some(mut ch) = journal {
                if j.tip != ch.base {
                    *j = ch;
                } else {
                    j.tip = ch.tip;
                    j.changes.append(&mut ch.changes);
                }
            } else if rebuilt {
                *j = Journal::at(base.projection.last_seq);
            }
        }
        st.remove(s);
        st.set_pinned(s, base.bytes);
        if base.bytes <= st.budget {
            st.bytes = st.bytes.saturating_add(base.bytes);
            st.map.insert(s, base.clone());
            st.evict();
        }
        Ok(base)
    }
    pub(crate) fn apply_live_envelopes(&self, events: &[(Sid, Env)]) {
        if events.is_empty() {
            return;
        }
        let (ep, reg) = (self.epoch.load(Ordering::Acquire), self.stateful());
        let mut by_s: HashMap<Sid, Vec<Env>> = HashMap::new();
        for (s, env) in events {
            by_s.entry(*s).or_default().push(env.clone());
        }
        for (s, envs) in by_s {
            let Some(base) = self.get(s) else { continue };
            let tail: Vec<_> = envs
                .into_iter()
                .filter(|e| e.seq.0 > base.projection.last_seq)
                .collect();
            if !tail.is_empty()
                && self
                    .apply_tail_and_store(s, base, false, (&tail, &[]), (&reg, ep))
                    .is_err()
            {
                self.remove_all([s]);
            }
        }
    }
}

fn step_reducers(
    map: &mut BTreeMap<String, Gen>,
    s: Sid,
    route: &[Arc<dyn StatefulReducer>],
    batch: &[&Env],
) -> Res<Vec<(PartId, String)>> {
    let mut ov = Vec::new();
    for r in route {
        let o = r.bundle_id();
        let mut g = match map.remove(o) {
            Some(b) => b,
            None => Gen::new(r, r.create_initial(s)?),
        };
        let b = r.apply_batch(g.lease.1, batch)?;
        if b.state.handle != g.lease.1 {
            let mut next = Gen::new(r, b.state);
            if !b.dirty {
                next.snap = Arc::clone(&g.snap);
            }
            g = next;
        } else if b.dirty {
            return Err(StoreError::Reducer(format!(
                "{o} mutated its base generation"
            )));
        } else {
            g.retained = b.state.retained_bytes;
        }
        map.insert(o.to_owned(), g);
        ov.extend(b.tool_output_overrides);
    }
    Ok(ov)
}

pub(crate) fn apply_tail<'a>(
    s: Sid,
    base: &mut Base,
    reg: &Registry,
    events: impl Iterator<Item = &'a Env>,
    mut journal: Option<&mut Journal>,
) -> Res<u64> {
    let proj = Arc::make_mut(&mut base.projection);
    let (mut states, mut events, mut batch, mut count) = (
        None::<BTreeMap<String, Gen>>,
        events.peekable(),
        Vec::new(),
        0u64,
    );
    while let Some(ev) = events.next() {
        let from = proj.last_seq;
        if ev.seq.0 <= from {
            continue;
        }
        count += 1;
        let Some((owner, route)) = reg.route(ev) else {
            proj.apply(ev);
            if let Some(j) = &mut journal
                && proj.last_seq > from
            {
                j.record(from, proj.last_seq, &ev.event);
            }
            continue;
        };
        batch.push(ev);
        while batch.len() < STATEFUL_REDUCER_BATCH_EVENTS
            && let Some(n) = events.next_if(|n| reg.route(n).map(|(o, _)| o) == Some(owner))
        {
            count += 1;
            batch.push(n);
        }
        for e in &batch {
            let f = proj.last_seq;
            if reg.by_owner.contains_key(owner) {
                proj.last_seq = e.seq.0;
            } else {
                proj.apply(e);
            }
            if let Some(j) = &mut journal {
                j.record(f, proj.last_seq, &e.event);
            }
        }
        let map = states.get_or_insert_with(|| {
            base.sidecar
                .as_ref()
                .map_or_else(BTreeMap::new, |sc| sc.states.clone())
        });
        let ov = step_reducers(map, s, route, &batch)?;
        batch.clear();
        if !ov.is_empty() {
            let mut m: HashMap<_, _> = ov.into_iter().collect();
            for p in proj
                .session
                .messages
                .iter_mut()
                .rev()
                .flat_map(|msg| &mut msg.parts)
            {
                if let PartProjection::Tool {
                    id,
                    eviction_notice,
                    ..
                } = p
                    && let Some(o) = m.remove(id)
                {
                    *eviction_notice = Some(o);
                    if m.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    if let Some(st) = states {
        base.sidecar = Sidecar::from_map(st);
    }
    Ok(count)
}

fn estimate_bytes(p: &Projection) -> usize {
    let mut n = std::mem::size_of::<Projection>()
        + p.session.workdir.as_deref().map_or(0, str::len)
        + p.session.title.as_deref().map_or(0, str::len);
    for m in &p.session.messages {
        n += std::mem::size_of_val(m);
        for part in &m.parts {
            n += std::mem::size_of_val(part)
                + match part {
                    PartProjection::Text { text, .. } | PartProjection::Reasoning { text, .. } => {
                        text.len()
                    }
                    PartProjection::Tool {
                        name,
                        state,
                        eviction_notice,
                        ..
                    } => {
                        name.as_str().len()
                            + eviction_notice.as_deref().map_or(0, str::len)
                            + match state {
                                ToolPartState::Pending { input, .. }
                                | ToolPartState::Running { input, .. } => input.to_string().len(),
                                ToolPartState::Completed { input, output, .. } => {
                                    input.to_string().len() + output.to_string().len()
                                }
                                ToolPartState::Error { message, .. } => message.len(),
                            }
                    }
                };
        }
    }
    n + p
        .extensions
        .iter()
        .map(|(k, v)| k.len() + v.to_string().len())
        .sum::<usize>()
}

fn seq_i64(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

pub(crate) async fn load_base(
    conn: &mut Conn,
    s: Sid,
    sig: &str,
    reg: &Registry,
) -> Res<Option<Base>> {
    let q =
        "SELECT reducer_version, last_seq, payload FROM projection_snapshot WHERE session_id = ?";
    let Some((ver, last_seq, payload)): Option<(i64, i64, Vec<u8>)> =
        sql_opt!(&mut *conn, q, s.storage_key())?
    else {
        return Ok(None);
    };
    if ver != i64::from(PROJECTION_REDUCER_VERSION) {
        return Ok(None);
    }
    let Some(mut proj) = Projection::decode_snapshot_with(&payload, sig)
        .ok()
        .filter(|p| seq_i64(p.last_seq) == last_seq)
    else {
        return Ok(None);
    };
    let sidecar = if reg.by_owner.is_empty() {
        None
    } else {
        Sidecar::restore(reg, s, &mut proj)?
    };
    let persisted_seq = proj.last_seq;
    let bytes = estimate_bytes(&proj) + sidecar.as_deref().map_or(0, Sidecar::bytes);
    Ok(Some(Base {
        projection: Arc::new(proj),
        sidecar,
        persisted_seq,
        unpersisted: 0,
        bytes,
    }))
}

async fn fetch_envelopes(conn: &mut Conn, s: Sid, min_seq: i64) -> Res<Vec<Env>> {
    let q = "SELECT seq, ts, payload FROM event_log WHERE session_id = ? AND seq >= ? ORDER BY seq";
    let rows: Vec<(i64, i64, String)> = sql_all!(&mut *conn, q, s.storage_key(), min_seq)?;
    rows.into_iter()
        .map(|(seq, ts, p)| decode_env(s, seq, ts, &p))
        .collect()
}

pub(crate) async fn load_tail(
    conn: &mut Conn,
    s: Sid,
    base: Option<Base>,
) -> Res<(Base, Vec<Env>, bool)> {
    let min_seq = base.as_ref().map_or(1, |b| seq_i64(b.projection.last_seq));
    let mut rows = fetch_envelopes(conn, s, min_seq).await?;
    let Some(b) = base else {
        return Ok((Base::default(), rows, true));
    };
    if b.projection.last_seq == 0 {
        return Ok((b, rows, false));
    }
    if rows
        .first()
        .is_some_and(|e| e.seq.0 == b.projection.last_seq)
    {
        rows.remove(0);
        return Ok((b, rows, false));
    }
    Ok((Base::default(), fetch_envelopes(conn, s, 1).await?, true))
}

pub(crate) async fn persist_snapshot(
    conn: &mut Conn,
    s: Sid,
    seq: u64,
    payload: &[u8],
) -> Res<bool> {
    let q = "INSERT INTO projection_snapshot (session_id, reducer_version, last_seq, payload) VALUES (?, ?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET reducer_version = excluded.reducer_version, last_seq = excluded.last_seq, payload = excluded.payload WHERE projection_snapshot.reducer_version != excluded.reducer_version OR projection_snapshot.last_seq < excluded.last_seq";
    let r = sql_exec!(
        conn,
        q,
        s.storage_key(),
        i64::from(PROJECTION_REDUCER_VERSION),
        seq_i64(seq),
        payload
    )?;
    Ok(r.rows_affected() > 0)
}

pub(crate) async fn fold_plain(conn: &mut Conn, s: Sid) -> Res<Projection> {
    let mut p = Projection::default();
    for env in fetch_envelopes(conn, s, 1).await? {
        p.apply(&env);
    }
    Ok(p)
}
