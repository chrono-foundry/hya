//! Deterministic in-memory host for bundle unit tests.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{Arc, Mutex, MutexGuard};

use hya_native_v3_wire::{
    bundle_runtime, ffi,
    rpc::{Encoded, MethodId},
};
use serde_json::Value;
use tokio::sync::Notify;

use crate::conduit::*;
use crate::conversion::{
    decode_body, decode_event, encode_envelope, encode_event, json, parse, required,
};
use crate::dispatch::{host::*, provider::oauth_host};
use crate::entry::Transport;
use crate::status::{
    STATUS_ABORTED as ABORTED, STATUS_ALREADY_EXISTS as EXISTS, STATUS_CLOSED as CLOSED,
    STATUS_FAILED_PRECONDITION as PRECOND, STATUS_INVALID_ARGUMENT as INVALID,
    STATUS_NOT_FOUND as NOT_FOUND, STATUS_PERMISSION_DENIED as DENIED,
    STATUS_UNIMPLEMENTED as UNIMPL,
};
use crate::wire::{self as w, host::*};
use crate::{
    AttachmentData, CallContext as C, Envelope, Event, EventSeq, Method, P, Packet, Projection, R,
    Res, SessionId, WireMessage, lock, ok,
};

type Scripted = Res<Encoded<AttachmentData>>;
type ReceiptObserver = Arc<dyn Fn(&TestHost, w::bundle::CommitNotice) + Send + Sync>;
type AeeReq = AppendExtensionEventRequest;
type AeeRes = AppendExtensionEventResponse;
type ResReq = ReadExtensionStateRequest;
type ResRes = ReadExtensionStateResponse;
type GtsRes = GetTransientStateResponse;
type IbaRes = InvokeBundleApiResponse;
type Key3 = (String, String, String);
const FENCE: &str = "hya.session.turn_fence";

#[derive(Default)]
struct State {
    now: i64,
    last_seq: u64,
    next: u64,
    entries: HashMap<Key3, (Value, u64, i64)>,
    transient: HashMap<Key3, Value>,
    claims: Claims,
    logs: BTreeMap<SessionId, Vec<Envelope>>,
    staged: HashMap<u64, Vec<(Event, Option<u64>)>>,
    prepared: HashMap<u64, Event>,
    scripts: HashMap<(u32, u32), VecDeque<Scripted>>,
    peers: HashMap<(String, i32, String), PeerReply>,
    hooks: HashMap<String, Value>,
    governor: Option<ConfigureRequest>,
    conduits: HashMap<u64, Queue>,
}

/// A successful or unsuccessful scripted peer reply.
pub struct PeerReply {
    /// HTTP status returned by the peer.
    pub status: u32,
    /// JSON body returned by the peer.
    pub body: Value,
    /// Exact extension events the peer offers the caller the right to append.
    pub offers: Vec<Event>,
}

/// Per-caller host state. Each instance models one bundle generation.
#[derive(Clone)]
pub struct TestHost {
    bundle: String,
    state: Arc<Mutex<State>>,
    grants: Vec<w::handshake::InterfaceGrant>,
    changed: Arc<Notify>,
    observer: Option<ReceiptObserver>,
}

macro_rules! pkt {
    ($o:ident : $t:ty => $($body:tt)*) => {{
        let mut $o = P::<$t>::default();
        $($body)*
        Ok::<_, crate::CallError>($o)
    }};
}
macro_rules! rpc {
    ($($name:ident ($self:ident, $ctx:pat, $req:ident : $in:ty) -> $out:ty { $($body:tt)* })*) => {
        $(async fn $name(&$self, $ctx: &C<'_>, $req: P<$in>) -> R<$out> { $($body)* })*
    };
}

impl TestHost {
    /// Start a blank host for one installed bundle identity.
    pub fn new(bundle: impl Into<String>) -> Self {
        let mut grants = Vec::new();
        for &(n, id, rev) in crate::dispatch::REVISIONS {
            if n.contains(".host.") || n.ends_with(".OAuthHost") {
                grants.push(w::handshake::InterfaceGrant {
                    interface: n.into(),
                    interface_id: id,
                    revision: rev,
                });
            }
        }
        Self {
            bundle: bundle.into(),
            state: Arc::default(),
            grants,
            changed: Arc::default(),
            observer: None,
        }
    }
    /// Set the observer for staged receipts. It runs outside the state lock.
    pub fn observe_commits(
        &mut self,
        f: impl Fn(&TestHost, w::bundle::CommitNotice) + Send + Sync + 'static,
    ) {
        self.observer = Some(Arc::new(f));
    }
    /// A typed call context with test-host authority.
    pub fn context(&self) -> C<'_> {
        self.scoped_context(0, 0, 0)
    }
    /// Assign tool staging and deadline data to a test call.
    pub fn scoped_context(&self, stg: u64, deadline_mono_ns: u64, budget_ns: u64) -> C<'_> {
        let hdr = bundle_runtime::Context {
            encoding: ffi::ENCODING_PROTOBUF,
            context_token: 0,
            deadline_mono_ns,
            budget_ns,
        };
        let tr = Transport::Test(self);
        C::new(hdr, tr, &self.grants, Default::default(), stg, stg == 0)
    }
    /// Current logical wall-clock time.
    pub fn now_millis(&self) -> i64 {
        self.st().now
    }
    /// Advance logical time. Waiters wake on a logical-clock change.
    pub fn advance(&self, millis: u64) {
        let d = i64::try_from(millis).unwrap_or(i64::MAX);
        {
            let mut s = self.st();
            s.now = s.now.saturating_add(d);
        }
        self.changed.notify_waiters();
    }
    /// Wait for the logical clock to reach the supplied time.
    pub async fn sleep_until(&self, time: i64) {
        loop {
            let n = self.changed.notified();
            if self.now_millis() >= time {
                break;
            }
            n.await;
        }
    }
    /// Install a session log. Use an empty vector for an empty session.
    pub fn seed(&self, session: SessionId, log: Vec<Envelope>) {
        let mut s = self.st();
        if let Some(last) = log.last() {
            s.last_seq = s.last_seq.max(last.seq.0);
        }
        s.logs.insert(session, log);
    }
    /// Read the committed log in sequence order.
    pub fn events(&self, session: SessionId) -> Vec<Envelope> {
        let s = self.st();
        s.logs.get(&session).cloned().unwrap_or_default()
    }
    /// Fold the committed session log.
    pub fn projection(&self, session: SessionId) -> Projection {
        Projection::from_events(&self.events(session))
    }
    /// Begin a staged transaction. Its token is passed to `scoped_context`.
    pub fn begin(&self) -> u64 {
        let mut s = self.st();
        let id = s.id();
        s.staged.insert(id, Vec::new());
        id
    }
    /// Apply the host result transaction and fire receipts after commit.
    pub fn finish(&self, stage: u64, commit: bool) -> Res<Vec<Envelope>> {
        let (rows, receipts) = {
            let mut s = self.st();
            let staged = s.staged.remove(&stage).ok_or(NOT_FOUND)?;
            if !commit {
                return Ok(Vec::new());
            }
            let (evs, rcpts): (Vec<_>, Vec<_>) = staged.into_iter().unzip();
            s.validate_targets(&evs)?;
            (s.append(evs), rcpts)
        };
        if let Some(obs) = &self.observer {
            for receipt_id in receipts.into_iter().flatten() {
                obs(
                    self,
                    w::bundle::CommitNotice {
                        receipt_id,
                        staging_token: stage,
                    },
                );
            }
        }
        Ok(rows)
    }
    /// Queue an exact typed reply or a terminal failure for any generated method.
    pub fn script<I: WireMessage, O: WireMessage>(&self, m: Method<I, O>, reply: R<O>) -> Res<()> {
        let r = reply.and_then(|r| r.encode(ffi::ENCODING_PROTOBUF));
        let mut s = self.st();
        s.scripts
            .entry((m.id.interface, m.id.method))
            .or_default()
            .push_back(r);
        Ok(())
    }
    /// Register a peer response keyed by bundle, method, and path.
    pub fn peer(&self, b: impl Into<String>, m: w::HttpMethod, p: impl Into<String>, r: PeerReply) {
        self.st().peers.insert((b.into(), m as i32, p.into()), r);
    }
    /// Register a declared hook response for the point.
    pub fn hook(&self, point: impl Into<String>, output: Value) {
        self.st().hooks.insert(point.into(), output);
    }
    /// Read the most recently installed stream-governor policy.
    pub fn governor(&self) -> Option<ConfigureRequest> {
        self.st().governor.clone()
    }
    /// Allocate a memory conduit for a scripted stream or test transfer.
    pub fn open_conduit(&self, c: ConduitConfig) -> Res<Conduit<'_>> {
        let hdr = size_of::<ffi::ConduitRecordHeader>() as u64;
        let dir_ok = matches!(c.direction, BUNDLE_TO_HOST | HOST_TO_BUNDLE);
        let cls_ok = matches!(
            c.delivery_class,
            DELIVERY_LOSSLESS_ORDERED | DELIVERY_CONFLATABLE | DELIVERY_DROPPABLE
        );
        let b_ok = c.session_byte_cap >= hdr && c.session_byte_cap <= c.global_byte_cap / 2;
        let r_ok = c.session_record_cap != 0 && c.session_record_cap <= c.global_record_cap / 2;
        ok(
            dir_ok && cls_ok && c.record_kind != 0 && b_ok && r_ok,
            INVALID,
        )?;
        let mut s = self.st();
        let id = s.id();
        s.conduits.insert(id, Queue(c, BTreeMap::new(), 0));
        Ok(Conduit::memory(id, self))
    }
    /// Feed the host side of a scripted stream.
    pub async fn send_stream(&self, id: u64, r: &mut ConduitBatch) -> Res<ConduitPushBatchResult> {
        self.push_dir(id, r, HOST_TO_BUNDLE).await
    }
    /// Drain the host side of a bundle-to-host conduit.
    pub async fn receive_stream(&self, id: u64, sess: u64, cap: usize) -> Res<ConduitBatch> {
        self.read_dir(id, sess, cap, BUNDLE_TO_HOST).await
    }
    fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
    pub(crate) fn conduit(&self, id: u64) -> Res<Conduit<'_>> {
        ok(self.st().conduits.contains_key(&id), CLOSED)?;
        Ok(Conduit::memory(id, self))
    }
    pub(crate) fn close_conduit(&self, id: u64) -> Res<u64> {
        let q = self.st().conduits.remove(&id).ok_or(CLOSED)?;
        self.changed.notify_waiters();
        let loss = q.0.delivery_class == DELIVERY_LOSSLESS_ORDERED;
        Ok(if loss {
            q.1.values().map(|r| r.len() as u64).sum()
        } else {
            0
        })
    }
    pub(crate) fn release_handles(&self, ids: &[u64]) {
        let mut s = self.st();
        for id in ids {
            s.prepared.remove(id);
        }
    }
    async fn on_conduit<T>(
        &self,
        id: u64,
        dir: u32,
        mut f: impl FnMut(&mut Queue) -> Res<(bool, Option<T>)>,
    ) -> Res<T> {
        loop {
            let n = self.changed.notified();
            let (wake, done) = {
                let mut s = self.st();
                let q = s.conduits.get_mut(&id).ok_or(CLOSED)?;
                ok(q.0.direction == dir, PRECOND)?;
                f(q)?
            };
            if wake {
                self.changed.notify_waiters();
            }
            if let Some(v) = done {
                return Ok(v);
            }
            if !wake {
                n.await;
            }
        }
    }
    pub(crate) async fn push_dir(
        &self,
        id: u64,
        r: &mut ConduitBatch,
        d: u32,
    ) -> Res<ConduitPushBatchResult> {
        let mut tot = ConduitPushBatchResult::default();
        if r.is_empty() {
            return Ok(tot);
        }
        self.on_conduit(id, d, |q| {
            let p = q.push(r)?;
            tot.consumed += p.consumed;
            tot.conflated += p.conflated;
            tot.dropped += p.dropped;
            Ok((p.consumed != 0, r.is_empty().then_some(tot)))
        })
        .await
    }
    pub(crate) async fn read_dir(&self, id: u64, s: u64, c: usize, dir: u32) -> Res<ConduitBatch> {
        ok(c != 0, INVALID)?;
        self.on_conduit(id, dir, |q| {
            let out = q.read(s, c);
            Ok((!out.is_empty(), (!out.is_empty()).then_some(out)))
        })
        .await
    }
    pub(crate) async fn dispatch(
        &self,
        c: &C<'_>,
        id: MethodId,
        p: Encoded<AttachmentData>,
    ) -> Scripted {
        let hit = self
            .st()
            .scripts
            .get_mut(&(id.interface, id.method))
            .and_then(VecDeque::pop_front);
        if let Some(r) = hit {
            return r;
        }
        macro_rules! route {
            ($($s:ident),*) => { match id.interface {
                $($s::ID => $s::dispatch(self, c, $s::REVISION, id.method, ffi::ENCODING_PROTOBUF, p).await,)*
                _ => Err(UNIMPL.into()),
            }};
        }
        route! {
            session_store, bundle_storage, turn_runner, model_caller, event_bus, catalog_reader,
            extension_registry, deadline_service, background_jobs, busy_leases, stream_governor,
            rewrite_host, tool_host, oauth_host
        }
    }
}

impl State {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    fn validate_targets(&self, evs: &[Event]) -> Res<()> {
        let good = evs
            .iter()
            .all(|e| e.session().is_none_or(|id| self.logs.contains_key(&id)));
        ok(good, NOT_FOUND)
    }
    fn append(&mut self, evs: Vec<Event>) -> Vec<Envelope> {
        let mut rows = Vec::new();
        for event in evs {
            let Some(log) = event.session().and_then(|s| self.logs.get_mut(&s)) else {
                continue;
            };
            self.last_seq += 1;
            let row = Envelope {
                seq: EventSeq(self.last_seq),
                ts_millis: self.now,
                event,
            };
            log.push(row.clone());
            rows.push(row);
        }
        rows
    }
    fn commit(
        &mut self,
        b: &str,
        f: Option<&w::SessionFence>,
        evs: Vec<Event>,
    ) -> Res<Vec<Envelope>> {
        self.claims.check_fence(b, f, self.now)?;
        self.validate_targets(&evs)?;
        Ok(self.append(evs))
    }
}

fn body<M>(p: &P<M>, b: &Option<w::AttachmentRef>) -> Res<Value> {
    Ok(decode_body(p, b)?.unwrap_or(Value::Null))
}
fn limit(n: u32) -> usize {
    if n == 0 { 32 } else { n.min(32) as usize }
}
fn ext<M>(p: &P<M>, sess: &str, b: &str, k: &str, pl: &Option<w::AttachmentRef>) -> Res<Event> {
    let (session, payload) = (parse(sess)?, body(p, pl)?);
    Ok(Event::Extension {
        session,
        bundle: b.into(),
        kind: k.into(),
        payload,
    })
}
fn encode_rows<M>(o: &mut P<M>, rows: &[Envelope]) -> Res<Vec<w::Envelope>> {
    rows.iter().map(|row| encode_envelope(o, row)).collect()
}
fn k3(a: &str, b: &str, c: &str) -> Key3 {
    (a.into(), b.into(), c.into())
}

impl session_store::Handler<C<'_>, AttachmentData> for TestHost {
    rpc! {
        session_exists(self, _, r: w::SessionRef) -> SessionExistsResponse {
            let id = parse(&r.message.session)?;
            Ok(Packet::new(SessionExistsResponse { exists: self.st().logs.contains_key(&id) }))
        }
        runtime_owner_id(self, _, _r: w::Empty) -> RuntimeOwnerIdResponse {
            Ok(Packet::new(RuntimeOwnerIdResponse { owner_run_id: Some(uuid::Uuid::from_u128(1).to_string()) }))
        }
        read_events(self, _, r: ReadEventsRequest) -> ReadEventsResponse {
            let (log, rng) = (self.events(parse(&r.message.session)?), r.message.range.unwrap_or_default());
            let (lim, lo, hi) = (limit(rng.limit), rng.after.unwrap_or(0), rng.through.unwrap_or(u64::MAX));
            pkt!(o: ReadEventsResponse => for row in log.iter().filter(|e| e.seq.0 > lo && e.seq.0 <= hi) {
                if o.message.envelopes.len() == lim {
                    o.message.next_after = o.message.envelopes.last().map(|r| r.seq);
                    break;
                }
                let enc = encode_envelope(&mut o, row)?;
                o.message.envelopes.push(enc);
            })
        }
        append_events(self, _, r: AppendEventsRequest) -> AppendEventsResponse {
            let mut r = r;
            let (sess, raw) = (parse(&r.message.session)?, std::mem::take(&mut r.message.events));
            let mut evs = Vec::with_capacity(raw.len());
            for e in raw {
                let ev = decode_event(&r, sess, e)?;
                ok(!matches!(&ev, Event::Extension { bundle, .. } if bundle != &self.bundle), DENIED)?;
                evs.push(ev);
            }
            let rows = self.st().commit(&self.bundle, r.message.fence.as_ref(), evs)?;
            pkt!(o: AppendEventsResponse => o.message.envelopes = encode_rows(&mut o, &rows)?;)
        }
        append_extension_event(self, _, r: AeeReq) -> AeeRes {
            let m = &r.message;
            ok(m.bundle == self.bundle, DENIED)?;
            let ev = ext(&r, &m.session, &m.bundle, &m.kind, &m.payload)?;
            let rows = self.st().commit(&self.bundle, m.fence.as_ref(), vec![ev])?;
            pkt!(o: AeeRes => o.message.envelope = rows.first().map(|r| encode_envelope(&mut o, r)).transpose()?;)
        }
        read_extension_state(self, _, r: ResReq) -> ResRes {
            let proj = self.projection(parse(&r.message.session)?);
            pkt!(o: ResRes =>
                o.message.revision = proj.last_seq;
                o.message.value = proj.extensions.get(&r.message.bundle).map(|v| json(&mut o, v)).transpose()?;
            )
        }
        stage_extension_event(self, c, r: StageExtensionEventRequest) -> w::Empty {
            let m = &r.message;
            ok(m.bundle == self.bundle && c.staging_token == m.staging_token && m.staging_token != 0, DENIED)?;
            let ev = ext(&r, &m.target_session, &m.bundle, &m.kind, &m.payload)?;
            let mut s = self.st();
            let st = s.staged.get_mut(&m.staging_token).ok_or(DENIED)?;
            let dup = m.receipt_id.is_some_and(|id| id == 0 || st.iter().any(|(_, r)| *r == Some(id)));
            ok(!dup, INVALID)?;
            st.push((ev, m.receipt_id));
            Ok(Packet::default())
        }
        append_batch(self, _, r: AppendBatchRequest) -> AppendBatchResponse {
            let (m, mut s) = (&r.message, self.st());
            s.claims.validate_batch(&self.bundle, &r, s.now)?;
            let (mut toks, mut evs) = (HashSet::new(), Vec::new());
            for w in &m.events {
                let enc = required(w.event.clone(), "event")?;
                ok(!matches!(enc.payload, Some(w::event::Payload::AttachedEvent(_))), INVALID)?;
                let ev = decode_event(&r, parse(&w.session)?, enc)?;
                match (&ev, &w.capability) {
                    (Event::Extension { bundle, .. }, cap) if bundle != &self.bundle => {
                        let t = cap.as_ref().ok_or(DENIED)?.token;
                        ok(toks.insert(t) && s.prepared.get(&t) == Some(&ev), DENIED)?;
                    }
                    (_, Some(_)) => return Err(INVALID.into()),
                    _ => {}
                }
                evs.push(ev);
            }
            let exp: Vec<_> = m.expect.iter().map(|i| Ok((parse::<SessionId>(&i.session)?, i.seq))).collect::<Res<_>>()?;
            for t in toks { s.prepared.remove(&t); }
            s.validate_targets(&evs)?;
            for (id, seq) in exp {
                let log = s.logs.get(&id).ok_or(NOT_FOUND)?;
                ok(log.last().map_or(0, |r| r.seq.0) == seq, ABORTED)?;
            }
            pkt!(o: AppendBatchResponse =>
                if !m.acquire.is_empty() || !m.release.is_empty() {
                    s.claims = s.claims.prepare_batch(&self.bundle, &r, s.now, &mut o)?;
                }
                let rows = s.append(evs);
                o.message.envelopes = encode_rows(&mut o, &rows)?;
            )
        }
    }
}

impl extension_registry::Handler<C<'_>, AttachmentData> for TestHost {
    rpc! {
        has_bundle(self, _, r: HasBundleRequest) -> HasBundleResponse {
            let b = &r.message.bundle;
            let present = b == &self.bundle || self.st().peers.keys().any(|(k, _, _)| k == b);
            Ok(Packet::new(HasBundleResponse { present }))
        }
        invoke_bundle_api(self, _, r: w::BundleApiCall) -> IbaRes {
            let mut s = self.st();
            let key = (r.message.bundle, r.message.method, r.message.path);
            let route = s.peers.get(&key).ok_or(NOT_FOUND)?;
            let (status, offered, bval) = (route.status, route.offers.clone(), route.body.clone());
            pkt!(o: IbaRes =>
                let body = Some(json(&mut o, &bval)?);
                o.message.result = Some(w::BundleApiResult { status, body, prepared_event_offers: Vec::new() });
                if (200..300).contains(&status) {
                    let mut ready = Vec::with_capacity(offered.len());
                    for ev in offered {
                        let Event::Extension { session, bundle, .. } = &ev else { return Err(INVALID.into()) };
                        ok(bundle == &key.0, DENIED)?;
                        ready.push((ev.clone(), session.to_string(), encode_event(&mut o, &ev)?));
                    }
                    for (ev, session, enc) in ready {
                        let token = s.id();
                        s.prepared.insert(token, ev);
                        let capability = Some(w::PreparedEventCapability { token });
                        o.message.prepared_events.push(PreparedEvent { session, event: Some(enc), capability });
                    }
                }
            )
        }
        has_hook(self, _, r: HasHookRequest) -> HasHookResponse {
            Ok(Packet::new(HasHookResponse { present: self.st().hooks.contains_key(&r.message.point) }))
        }
        invoke_hook(self, _, r: InvokeHookRequest) -> InvokeHookResponse {
            pkt!(o: InvokeHookResponse => if let Some(v) = self.st().hooks.get(&r.message.point) {
                o.message.output = Some(json(&mut o, v)?);
            })
        }
    }
}

impl stream_governor::Handler<C<'_>, AttachmentData> for TestHost {
    rpc! {
        configure(self, _, r: ConfigureRequest) -> w::Empty {
            let mut caps = [0_u32; 3];
            for t in &r.message.tiers {
                let d = t.min_depth as usize;
                let good = d < 3 && caps[d] == 0 && t.capacity != 0 && t.reserved == t.capacity && t.max_depth == (d < 2).then_some(t.min_depth);
                ok(good, INVALID)?;
                caps[d] = t.capacity;
            }
            let sum = caps.into_iter().try_fold(0_u32, u32::checked_add);
            ok(!caps.contains(&0) && sum == Some(r.message.total_capacity), INVALID)?;
            let mut s = self.st();
            ok(s.governor.is_none(), EXISTS)?;
            s.governor = Some(r.message);
            Ok(Packet::default())
        }
    }
}

fn state_entry<M>(o: &mut P<M>, k: StateKey, v: &Value, version: u64, ts: i64) -> Res<StateEntry> {
    let value = Some(json(o, v)?);
    Ok(StateEntry {
        key: Some(k),
        value,
        version,
        updated_at_millis: ts,
    })
}

impl bundle_storage::Handler<C<'_>, AttachmentData> for TestHost {
    rpc! {
        acquire_claim(self, _, r: ClaimRequest) -> ClaimLease {
            let (meta, mut s) = (body(&r, &r.message.metadata)?, self.st());
            let now = s.now;
            let c = s.claims.acquire(&self.bundle, r.message, meta, now)?;
            pkt!(o: ClaimLease => o.message = c.encode(&mut o)?;)
        }
        renew_claim(self, _, r: RenewClaimRequest) -> ClaimLease {
            let l = required(r.message.lease.as_ref(), "claim lease")?;
            let (meta, mut s) = (body(&r, &l.metadata)?, self.st());
            let now = s.now;
            s.claims.validate_lease(&self.bundle, l, &meta, now)?;
            let c = s.claims.get_mut(&l.bundle, &l.resource_key).filter(|c| c.matches(l) && c.live(now)).ok_or(PRECOND)?;
            c.0.expires_at_millis = expiry(now, r.message.ttl_millis);
            pkt!(o: ClaimLease => o.message = c.encode(&mut o)?;)
        }
        release_claim(self, _, r: ClaimLease) -> w::Empty {
            let (meta, mut s) = (body(&r, &r.message.metadata)?, self.st());
            let now = s.now;
            s.claims.validate_lease(&self.bundle, &r.message, &meta, now)?;
            s.claims.release(&r.message)?;
            Ok(Packet::default())
        }
        read_claim(self, _, r: ReadClaimRequest) -> ReadClaimResponse {
            let s = self.st();
            let c = s.claims.live_opt(&r.message.bundle, &r.message.resource_key, s.now);
            pkt!(o: ReadClaimResponse => o.message.lease = c.map(|c| c.encode(&mut o)).transpose()?;)
        }
        list_claims(self, _, r: ListClaimsRequest) -> ListClaimsResponse {
            let (prefix, page) = (ns(&r.message.bundle), r.message.page.unwrap_or_default());
            let lim = limit(page.limit);
            let off = if page.cursor.is_empty() { 0 } else {
                let cur = std::str::from_utf8(&page.cursor).map_err(|_| INVALID)?;
                let (space, off) = cur.rsplit_once('@').ok_or(INVALID)?;
                ok(space == prefix, INVALID)?;
                parse(off)?
            };
            let s = self.st();
            pkt!(o: ListClaimsResponse =>
                let mut it = s.claims.0.values().filter(|c| c.0.bundle == prefix && c.live(s.now)).skip(off);
                for c in it.by_ref().take(lim) {
                    let l = c.encode(&mut o)?;
                    o.message.leases.push(l);
                }
                if it.next().is_some() { o.message.next_cursor = format!("{prefix}@{}", off + lim).into_bytes(); }
            )
        }
        get_state(self, _, r: StateKey) -> GetStateResponse {
            let (k, s) = (r.message, self.st());
            let found = s.entries.get(&k3(&k.bundle, &k.scope, &k.key));
            pkt!(o: GetStateResponse => o.message.entry = found.map(|(v, ver, ts)| state_entry(&mut o, k, v, *ver, *ts)).transpose()?;)
        }
        put_state(self, _, r: PutStateRequest) -> PutStateResponse {
            let k = required(r.message.key.clone(), "state key")?;
            ok(k.bundle == self.bundle, DENIED)?;
            let (lookup, val, mut s) = (k3(&k.bundle, &k.scope, &k.key), body(&r, &r.message.value)?, self.st());
            let cur = s.entries.get(&lookup).map_or(0, |e| e.1);
            ok(!r.message.expected_version.is_some_and(|e| e != cur), ABORTED)?;
            let (ver, ts) = (cur + 1, s.now);
            let out = pkt!(o: PutStateResponse => o.message.entry = Some(state_entry(&mut o, k, &val, ver, ts)?);)?;
            s.entries.insert(lookup, (val, ver, ts));
            Ok(out)
        }
        get_transient_state(self, _, r: TransientStateKey) -> GtsRes {
            let (k, s) = (r.message, self.st());
            let v = s.transient.get(&(k.bundle, k.session, k.key));
            pkt!(o: GtsRes => o.message.value = v.map(|v| json(&mut o, v)).transpose()?;)
        }
        set_transient_state(self, _, r: SetTransientStateRequest) -> w::Empty {
            let k = required(r.message.key.clone(), "transient state key")?;
            ok(k.bundle == self.bundle, DENIED)?;
            let (val, lookup, mut s) = (decode_body(&r, &r.message.value)?, (k.bundle, k.session, k.key), self.st());
            if let Some(v) = val { s.transient.insert(lookup, v); } else { s.transient.remove(&lookup); }
            Ok(Packet::default())
        }
    }
}

macro_rules! scripted { ($($s:ident),*) => { $(impl $s::Handler<C<'_>, AttachmentData> for TestHost {})* }; }
scripted! { turn_runner, model_caller, event_bus, catalog_reader, deadline_service }
scripted! { background_jobs, busy_leases, rewrite_host, tool_host, oauth_host }

#[derive(Clone, Default)]
struct Claims(BTreeMap<(String, String), Claim>);
#[derive(Clone)]
struct Claim(ClaimLease, Value, bool);

fn ns(name: &str) -> &str {
    if name == crate::SESSION_FENCE_CLAIMS {
        FENCE
    } else {
        name
    }
}
fn ckey(bundle: &str, key: &str) -> (String, String) {
    (ns(bundle).into(), key.into())
}
fn expiry(now: i64, ttl: u64) -> i64 {
    let d = i64::try_from(ttl).unwrap_or(i64::MAX);
    if ttl == 0 {
        i64::MAX
    } else {
        now.saturating_add(d)
    }
}
fn scope(b: &str, sp: &str, meta: &Value) -> Res<()> {
    let holder = meta.get("holder").and_then(Value::as_str);
    ok(
        if sp == FENCE {
            holder == Some(b)
        } else {
            sp == b
        },
        DENIED,
    )
}

impl Claim {
    fn live(&self, now: i64) -> bool {
        !self.2 && (self.0.expires_at_millis == i64::MAX || self.0.expires_at_millis > now)
    }
    fn encode<M>(&self, o: &mut P<M>) -> Res<ClaimLease> {
        let mut l = self.0.clone();
        l.metadata = Some(json(o, &self.1)?);
        Ok(l)
    }
    fn matches(&self, l: &ClaimLease) -> bool {
        self.0.owner_id == l.owner_id && self.0.epoch == l.epoch
    }
}

impl Claims {
    fn get_mut(&mut self, b: &str, k: &str) -> Option<&mut Claim> {
        self.0.get_mut(&ckey(b, k))
    }
    fn live_opt(&self, b: &str, k: &str, now: i64) -> Option<&Claim> {
        self.0.get(&ckey(b, k)).filter(|c| c.live(now))
    }
    fn acquire(&mut self, b: &str, mut req: ClaimRequest, meta: Value, now: i64) -> Res<Claim> {
        req.bundle = ns(&req.bundle).to_owned();
        scope(b, &req.bundle, &meta)?;
        ok(
            !req.resource_key.is_empty() && !req.owner_id.trim().is_empty(),
            INVALID,
        )?;
        if req.bundle == FENCE {
            req.resource_key = parse::<SessionId>(&req.resource_key)?.to_string();
            req.owner_id = parse::<uuid::Uuid>(&req.owner_id)?.to_string();
        }
        let key = (req.bundle.clone(), req.resource_key.clone());
        let epoch = match self.0.get(&key) {
            Some(c) if c.live(now) => return Err(ABORTED.into()),
            Some(c) => c.0.epoch + 1,
            None => 1,
        };
        let lease = ClaimLease {
            bundle: req.bundle,
            resource_key: req.resource_key,
            owner_id: req.owner_id,
            epoch,
            expires_at_millis: expiry(now, req.ttl_millis),
            metadata: None,
        };
        let c = Claim(lease, meta, false);
        self.0.insert(key, c.clone());
        Ok(c)
    }
    fn validate_lease(&self, b: &str, l: &ClaimLease, meta: &Value, now: i64) -> Res<()> {
        let sp = ns(&l.bundle);
        scope(b, sp, meta)?;
        if sp == FENCE {
            let c = self.live_opt(sp, &l.resource_key, now).ok_or(PRECOND)?;
            scope(b, sp, &c.1)?;
        }
        Ok(())
    }
    fn release(&mut self, l: &ClaimLease) -> Res<()> {
        let c = self
            .get_mut(&l.bundle, &l.resource_key)
            .filter(|c| c.matches(l))
            .ok_or(PRECOND)?;
        c.2 = true;
        Ok(())
    }
    fn check_fence(&self, b: &str, fence: Option<&w::SessionFence>, now: i64) -> Res<()> {
        let Some(f) = fence else { return Ok(()) };
        ok(f.holder_bundle == b, DENIED)?;
        let raw = if f.actor.is_empty() {
            &f.session
        } else {
            &f.actor
        };
        let actor: SessionId = parse(raw)?;
        ok(
            f.session.is_empty() || parse::<SessionId>(&f.session)? == actor,
            INVALID,
        )?;
        let c = self
            .live_opt(FENCE, &actor.to_string(), now)
            .ok_or(PRECOND)?;
        scope(b, FENCE, &c.1)?;
        let run = parse::<uuid::Uuid>(&f.owner_run_id)?.to_string();
        ok(c.0.epoch == f.epoch && c.0.owner_id == run, PRECOND)
    }
    fn validate_batch(&self, b: &str, r: &P<AppendBatchRequest>, now: i64) -> Res<()> {
        self.check_fence(b, r.message.fence.as_ref(), now)?;
        for c in &r.message.acquire {
            scope(b, ns(&c.bundle), &body(r, &c.metadata)?)?;
        }
        for l in &r.message.release {
            self.validate_lease(b, l, &body(r, &l.metadata)?, now)?;
        }
        Ok(())
    }
    fn prepare_batch(
        &self,
        b: &str,
        r: &P<AppendBatchRequest>,
        now: i64,
        o: &mut P<AppendBatchResponse>,
    ) -> Res<Self> {
        let mut cs = self.clone();
        for c in &r.message.acquire {
            let acq = cs
                .acquire(b, c.clone(), body(r, &c.metadata)?, now)?
                .encode(o)?;
            o.message.acquired.push(acq);
        }
        for l in &r.message.release {
            cs.release(l)?;
        }
        Ok(cs)
    }
}

struct Queue(ConduitConfig, BTreeMap<u64, ConduitBatch>, u64);

fn charge(r: &ConduitRecord) -> u64 {
    (size_of::<ffi::ConduitRecordHeader>() + r.payload.len()) as u64
}

impl Queue {
    fn fits(&self, lane: u64, item: &ConduitRecord, repl: Option<&ConduitRecord>) -> bool {
        let sum = |b: &ConduitBatch| b.iter().map(charge).sum::<u64>();
        let (b, saved, rc) = (
            charge(item),
            repl.map_or(0, charge),
            usize::from(repl.is_none()),
        );
        let s = self.1.get(&lane);
        let gb: u64 = self.1.values().map(sum).sum();
        let gc: usize = self.1.values().map(VecDeque::len).sum();
        s.map_or(0, sum) + b - saved <= self.0.session_byte_cap
            && gb + b - saved <= self.0.global_byte_cap
            && s.map_or(0, VecDeque::len) + rc <= self.0.session_record_cap
            && gc + rc <= self.0.global_record_cap
    }
    fn push(&mut self, batch: &mut ConduitBatch) -> Res<ConduitPushBatchResult> {
        let cap = self.0.session_byte_cap;
        let ok_b = batch
            .iter()
            .all(|i| i.session_id != 0 && i.kind != 0 && charge(i) <= cap);
        ok(ok_b, INVALID)?;
        let mut res = ConduitPushBatchResult::default();
        while let Some(item) = batch.front() {
            let lane = item.session_id;
            let confl = self.0.delivery_class == DELIVERY_CONFLATABLE;
            let pos = |q: &ConduitBatch| {
                q.iter()
                    .position(|o| o.conflation_key == item.conflation_key)
            };
            let repl = confl.then(|| self.1.get(&lane).and_then(pos)).flatten();
            let fits = self.fits(lane, item, repl.and_then(|i| self.1.get(&lane)?.get(i)));
            if !fits && self.0.delivery_class != DELIVERY_DROPPABLE {
                break;
            }
            let Some(item) = batch.pop_front() else { break };
            res.consumed += 1;
            if fits {
                let q = self.1.entry(lane).or_default();
                if let Some(i) = repl {
                    q.remove(i);
                    res.conflated += 1;
                }
                q.push_back(item);
            } else {
                res.dropped += 1;
            }
        }
        Ok(res)
    }
    fn read(&mut self, sess: u64, cap: usize) -> ConduitBatch {
        let mut out = ConduitBatch::new();
        while out.len() < cap {
            let next = self.1.range((Excluded(self.2), Unbounded)).next();
            let pick = next.or_else(|| self.1.first_key_value()).map(|(&id, _)| id);
            let Some(id) = (if sess != 0 { Some(sess) } else { pick }) else {
                break;
            };
            let Some(lane) = self.1.get_mut(&id) else {
                break;
            };
            if let Some(item) = lane.pop_front() {
                out.push_back(item);
            }
            if lane.is_empty() {
                self.1.remove(&id);
            }
            self.2 = id;
        }
        out
    }
}
