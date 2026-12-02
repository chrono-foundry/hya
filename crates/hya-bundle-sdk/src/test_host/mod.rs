//! Deterministic in-memory host for bundle unit tests.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::{
    bundle_runtime, ffi,
    rpc::{Encoded, MethodId},
};
use tokio::sync::Notify;

use crate::conduit::{Conduit, ConduitBatch, ConduitConfig};
use crate::conversion::{
    decode_body, decode_event, encode_envelope, encode_event, json, parse, required,
};
use crate::dispatch::host::*;
use crate::entry::{Result, Transport};
use crate::wire::{self as w, host as h};
use crate::{
    AttachmentData, CallContext, Envelope, Event, EventSeq, Method, Packet, Projection, SessionId,
    WireMessage, lock,
};

mod claims;
mod conduits;
mod storage;

type Reply<M> = Result<Packet<M, AttachmentData>>;
type Scripted = Result<Encoded<AttachmentData>>;
type Route = (String, i32, String);
type ReceiptObserver = Arc<dyn Fn(&TestHost, w::bundle::CommitNotice) + Send + Sync>;

#[derive(Default)]
struct State {
    now: i64,
    last_seq: u64,
    storage: storage::Storage,
    claims: claims::Claims,
    next: u64,
    logs: BTreeMap<SessionId, Vec<Envelope>>,
    staged: HashMap<u64, Vec<(Event, Option<u64>)>>,
    prepared: HashMap<u64, Event>,
    scripts: HashMap<(u32, u32), VecDeque<Scripted>>,
    peers: HashMap<Route, PeerReply>,
    hooks: HashMap<String, serde_json::Value>,
    governor: Option<h::ConfigureRequest>,
    conduits: HashMap<u64, conduits::Queue>,
}

/// A successful or unsuccessful scripted peer reply.
pub struct PeerReply {
    /// HTTP status returned by the peer.
    pub status: u32,
    /// JSON body returned by the peer.
    pub body: serde_json::Value,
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

impl TestHost {
    /// Start a blank host for one installed bundle identity.
    pub fn new(bundle: impl Into<String>) -> Self {
        Self {
            bundle: bundle.into(),
            state: Arc::default(),
            grants: crate::dispatch::REVISIONS
                .iter()
                .filter(|(name, _, _)| name.contains(".host.") || name.ends_with(".OAuthHost"))
                .map(|&(name, id, revision)| w::handshake::InterfaceGrant {
                    interface: name.into(),
                    interface_id: id,
                    revision,
                })
                .collect(),
            changed: Arc::default(),
            observer: None,
        }
    }

    /// Set the observer for staged receipts. It runs outside the state lock.
    pub fn observe_commits(
        &mut self,
        observe: impl Fn(&TestHost, w::bundle::CommitNotice) + Send + Sync + 'static,
    ) {
        self.observer = Some(Arc::new(observe));
    }

    /// A typed call context with test-host authority.
    pub fn context(&self) -> CallContext<'_> {
        self.scoped_context(0, 0, 0)
    }

    /// Assign tool staging and deadline data to a test call.
    pub fn scoped_context(
        &self,
        staging_token: u64,
        deadline_mono_ns: u64,
        budget_ns: u64,
    ) -> CallContext<'_> {
        CallContext {
            header: bundle_runtime::Context {
                encoding: ffi::ENCODING_PROTOBUF,
                context_token: 0,
                deadline_mono_ns,
                budget_ns,
            },
            transport: Transport::Test(self),
            grants: &self.grants,
            cancellation: Default::default(),
            staging_token,
            may_start_service: staging_token == 0,
        }
    }

    /// Current logical wall-clock time.
    pub fn now_millis(&self) -> i64 {
        lock(&self.state).now
    }

    /// Advance logical time. Waiters wake on a logical-clock change.
    pub fn advance(&self, millis: u64) {
        let mut state = lock(&self.state);
        state.now = state
            .now
            .saturating_add(i64::try_from(millis).unwrap_or(i64::MAX));
        drop(state);
        self.changed.notify_waiters();
    }

    /// Wait for the logical clock to reach the supplied time.
    pub async fn sleep_until(&self, time: i64) {
        loop {
            let changed = self.changed.notified();
            if self.now_millis() >= time {
                break;
            }
            changed.await;
        }
    }

    /// Install a session log. Use an empty vector for an empty session.
    pub fn seed(&self, session: SessionId, log: Vec<Envelope>) {
        let mut state = lock(&self.state);
        if let Some(last) = log.last() {
            state.last_seq = state.last_seq.max(last.seq.0);
        }
        state.logs.insert(session, log);
    }

    /// Read the committed log in sequence order.
    pub fn events(&self, session: SessionId) -> Vec<Envelope> {
        lock(&self.state)
            .logs
            .get(&session)
            .cloned()
            .unwrap_or_default()
    }

    /// Fold the committed session log.
    pub fn projection(&self, session: SessionId) -> Projection {
        Projection::from_events(&self.events(session))
    }

    /// Begin a staged transaction. Its token is passed to `scoped_context`.
    pub fn begin(&self) -> u64 {
        let mut state = lock(&self.state);
        let id = state.id();
        state.staged.insert(id, Vec::new());
        id
    }

    /// Apply the host result transaction and fire receipts after the events
    /// are visible. Aborted and unsuccessful transactions fire no receipts.
    pub fn finish(&self, stage: u64, commit: bool) -> Result<Vec<Envelope>> {
        let (rows, receipts) = {
            let mut state = lock(&self.state);
            let staged = state.staged.remove(&stage).ok_or(ffi::STATUS_NOT_FOUND)?;
            if !commit {
                return Ok(Vec::new());
            }
            let (events, receipts): (Vec<_>, Vec<_>) = staged.into_iter().unzip();
            state.validate_targets(&events)?;
            (state.append(events), receipts)
        };
        if let Some(observer) = &self.observer {
            for id in receipts.into_iter().flatten() {
                observer(
                    self,
                    w::bundle::CommitNotice {
                        receipt_id: id,
                        staging_token: stage,
                    },
                );
            }
        }
        Ok(rows)
    }

    /// Queue an exact typed reply or a terminal failure for any generated method.
    pub fn script<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        reply: Reply<O>,
    ) -> Result<()> {
        let reply = match reply {
            Ok(reply) => Ok(reply.encode(ffi::ENCODING_PROTOBUF)?),
            Err(error) => Err(error),
        };
        lock(&self.state)
            .scripts
            .entry((method.id.interface, method.id.method))
            .or_default()
            .push_back(reply);
        Ok(())
    }

    /// Register a peer response keyed by bundle, method, and path.
    pub fn peer(
        &self,
        bundle: impl Into<String>,
        method: w::HttpMethod,
        path: impl Into<String>,
        reply: PeerReply,
    ) {
        lock(&self.state)
            .peers
            .insert((bundle.into(), method as i32, path.into()), reply);
    }

    /// Register a declared hook response for the point.
    pub fn hook(&self, point: impl Into<String>, output: serde_json::Value) {
        lock(&self.state).hooks.insert(point.into(), output);
    }

    /// Read the most recently installed stream-governor policy.
    pub fn governor(&self) -> Option<h::ConfigureRequest> {
        lock(&self.state).governor.clone()
    }

    pub(crate) fn release_handles(&self, ids: &[u64]) {
        let mut state = lock(&self.state);
        for id in ids {
            state.prepared.remove(id);
        }
    }

    pub(crate) async fn dispatch(
        &self,
        ctx: &CallContext<'_>,
        id: MethodId,
        packet: Encoded<AttachmentData>,
    ) -> Scripted {
        if let Some(reply) = lock(&self.state)
            .scripts
            .get_mut(&(id.interface, id.method))
            .and_then(VecDeque::pop_front)
        {
            return reply;
        }
        macro_rules! route {
            ($($service:ident),* $(,)?) => {
                match id.interface {
                    $($service::ID => $service::dispatch(self, ctx, $service::REVISION, id.method, ffi::ENCODING_PROTOBUF, packet).await,)*
                    _ => Err(ffi::STATUS_UNIMPLEMENTED.into()),
                }
            };
        }
        route!(
            session_store,
            bundle_storage,
            turn_runner,
            model_caller,
            event_bus,
            catalog_reader,
            extension_registry,
            deadline_service,
            background_jobs,
            busy_leases,
            stream_governor,
            rewrite_host,
            tool_host,
            oauth_host
        )
    }
}

use crate::dispatch::provider::oauth_host;

impl State {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn validate_targets(&self, events: &[Event]) -> Result<()> {
        if events
            .iter()
            .any(|e| e.session().is_none_or(|id| !self.logs.contains_key(&id)))
        {
            return Err(ffi::STATUS_NOT_FOUND.into());
        }
        Ok(())
    }

    fn append(&mut self, events: Vec<Event>) -> Vec<Envelope> {
        events
            .into_iter()
            .filter_map(|event| {
                let log = self.logs.get_mut(&event.session()?)?;
                self.last_seq += 1;
                let seq = EventSeq(self.last_seq);
                let row = Envelope {
                    seq,
                    ts_millis: self.now,
                    event,
                };
                log.push(row.clone());
                Some(row)
            })
            .collect()
    }
}

impl session_store::Handler<CallContext<'_>, AttachmentData> for TestHost {
    async fn session_exists(
        &self,
        _: &CallContext<'_>,
        req: Packet<w::SessionRef, AttachmentData>,
    ) -> Reply<h::SessionExistsResponse> {
        let exists = lock(&self.state)
            .logs
            .contains_key(&parse(&req.message.session)?);
        Ok(Packet::new(h::SessionExistsResponse { exists }))
    }

    async fn runtime_owner_id(
        &self,
        _: &CallContext<'_>,
        _: Packet<w::Empty, AttachmentData>,
    ) -> Reply<h::RuntimeOwnerIdResponse> {
        Ok(Packet::new(h::RuntimeOwnerIdResponse {
            owner_run_id: Some(uuid::Uuid::from_u128(1).to_string()),
        }))
    }

    async fn read_events(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ReadEventsRequest, AttachmentData>,
    ) -> Reply<h::ReadEventsResponse> {
        let log = self.events(parse(&req.message.session)?);
        let range = req.message.range.unwrap_or_default();
        let limit = if range.limit == 0 {
            32
        } else {
            range.limit.min(32)
        } as usize;
        let after = range.after.unwrap_or(0);
        let through = range.through.unwrap_or(u64::MAX);
        let mut reply = Packet::<h::ReadEventsResponse, _>::default();
        for row in log.iter().filter(|e| e.seq.0 > after && e.seq.0 <= through) {
            if reply.message.envelopes.len() == limit {
                reply.message.next_after = reply.message.envelopes.last().map(|row| row.seq);
                break;
            }
            let encoded = encode_envelope(&mut reply, row)?;
            reply.message.envelopes.push(encoded);
        }
        Ok(reply)
    }

    async fn append_events(
        &self,
        _: &CallContext<'_>,
        mut req: Packet<h::AppendEventsRequest, AttachmentData>,
    ) -> Reply<h::AppendEventsResponse> {
        let session = parse(&req.message.session)?;
        let events = std::mem::take(&mut req.message.events)
            .into_iter()
            .map(|event| decode_event(&req, session, event))
            .collect::<Result<Vec<_>>>()?;
        if events
            .iter()
            .any(|event| matches!(event, Event::Extension { bundle, .. } if bundle != &self.bundle))
        {
            return Err(ffi::STATUS_PERMISSION_DENIED.into());
        }
        let mut state = lock(&self.state);
        state
            .claims
            .check_fence(&self.bundle, req.message.fence.as_ref(), state.now)?;
        state.validate_targets(&events)?;
        let mut reply = Packet::<h::AppendEventsResponse, _>::default();
        for row in state.append(events) {
            let encoded = encode_envelope(&mut reply, &row)?;
            reply.message.envelopes.push(encoded);
        }
        Ok(reply)
    }

    async fn append_extension_event(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::AppendExtensionEventRequest, AttachmentData>,
    ) -> Reply<h::AppendExtensionEventResponse> {
        let msg = &req.message;
        if msg.bundle != self.bundle {
            return Err(ffi::STATUS_PERMISSION_DENIED.into());
        }
        let event = Event::Extension {
            session: parse(&msg.session)?,
            bundle: msg.bundle.clone(),
            kind: msg.kind.clone(),
            payload: decode_body(&req, &msg.payload)?.unwrap_or(serde_json::Value::Null),
        };
        let mut state = lock(&self.state);
        state
            .claims
            .check_fence(&self.bundle, msg.fence.as_ref(), state.now)?;
        state.validate_targets(std::slice::from_ref(&event))?;
        let mut reply = Packet::<h::AppendExtensionEventResponse, _>::default();
        reply.message.envelope = state
            .append(vec![event])
            .first()
            .map(|row| encode_envelope(&mut reply, row))
            .transpose()?;
        Ok(reply)
    }

    async fn read_extension_state(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ReadExtensionStateRequest, AttachmentData>,
    ) -> Reply<h::ReadExtensionStateResponse> {
        let projection = self.projection(parse(&req.message.session)?);
        let mut reply = Packet::new(h::ReadExtensionStateResponse {
            value: None,
            revision: projection.last_seq,
        });
        reply.message.value = projection
            .extensions
            .get(&req.message.bundle)
            .map(|value| json(&mut reply, value))
            .transpose()?;
        Ok(reply)
    }

    async fn stage_extension_event(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<h::StageExtensionEventRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        let msg = &req.message;
        if msg.bundle != self.bundle
            || ctx.staging_token != msg.staging_token
            || msg.staging_token == 0
        {
            return Err(ffi::STATUS_PERMISSION_DENIED.into());
        }
        let event = Event::Extension {
            session: parse(&msg.target_session)?,
            bundle: msg.bundle.clone(),
            kind: msg.kind.clone(),
            payload: decode_body(&req, &msg.payload)?.unwrap_or(serde_json::Value::Null),
        };
        let mut state = lock(&self.state);
        let staged = state
            .staged
            .get_mut(&msg.staging_token)
            .ok_or(ffi::STATUS_PERMISSION_DENIED)?;
        if msg
            .receipt_id
            .is_some_and(|id| id == 0 || staged.iter().any(|(_, receipt)| *receipt == Some(id)))
        {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        staged.push((event, msg.receipt_id));
        Ok(Packet::default())
    }

    async fn append_batch(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::AppendBatchRequest, AttachmentData>,
    ) -> Reply<h::AppendBatchResponse> {
        let msg = &req.message;
        let mut state = lock(&self.state);
        state.claims.validate_batch(&self.bundle, &req, state.now)?;
        let mut tokens = HashSet::new();
        let mut events = Vec::new();
        for write in &msg.events {
            let encoded = required(write.event.clone(), "event")?;
            if matches!(encoded.payload, Some(w::event::Payload::AttachedEvent(_))) {
                return Err(ffi::STATUS_INVALID_ARGUMENT.into());
            }
            let event = decode_event(&req, parse(&write.session)?, encoded)?;
            match (&event, &write.capability) {
                (Event::Extension { bundle, .. }, capability) if bundle != &self.bundle => {
                    let token = capability
                        .as_ref()
                        .ok_or(ffi::STATUS_PERMISSION_DENIED)?
                        .token;
                    if !tokens.insert(token) || state.prepared.get(&token) != Some(&event) {
                        return Err(ffi::STATUS_PERMISSION_DENIED.into());
                    }
                }
                (_, Some(_)) => return Err(ffi::STATUS_INVALID_ARGUMENT.into()),
                _ => {}
            }
            events.push(event);
        }
        let expected = msg
            .expect
            .iter()
            .map(|item| Ok((parse::<SessionId>(&item.session)?, item.seq)))
            .collect::<Result<Vec<_>>>()?;
        for token in tokens {
            state.prepared.remove(&token);
        }
        state.validate_targets(&events)?;
        for (id, seq) in expected {
            let actual = state
                .logs
                .get(&id)
                .ok_or(ffi::STATUS_NOT_FOUND)?
                .last()
                .map_or(0, |row| row.seq.0);
            if actual != seq {
                return Err(ffi::STATUS_ABORTED.into());
            }
        }
        let mut reply = Packet::<h::AppendBatchResponse, _>::default();
        if !msg.acquire.is_empty() || !msg.release.is_empty() {
            state.claims = state
                .claims
                .prepare_batch(&self.bundle, &req, state.now, &mut reply)?;
        }
        for event in state.append(events) {
            let event = encode_envelope(&mut reply, &event)?;
            reply.message.envelopes.push(event);
        }
        Ok(reply)
    }
}

impl extension_registry::Handler<CallContext<'_>, AttachmentData> for TestHost {
    async fn has_bundle(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::HasBundleRequest, AttachmentData>,
    ) -> Reply<h::HasBundleResponse> {
        let present = req.message.bundle == self.bundle
            || lock(&self.state)
                .peers
                .keys()
                .any(|(bundle, _, _)| bundle == &req.message.bundle);
        Ok(Packet::new(h::HasBundleResponse { present }))
    }

    async fn invoke_bundle_api(
        &self,
        _: &CallContext<'_>,
        req: Packet<w::BundleApiCall, AttachmentData>,
    ) -> Reply<h::InvokeBundleApiResponse> {
        let mut state = lock(&self.state);
        let key = (req.message.bundle, req.message.method, req.message.path);
        let route = state.peers.get(&key).ok_or(ffi::STATUS_NOT_FOUND)?;
        let status = route.status;
        let offered = route.offers.clone();
        let mut reply = Packet::<h::InvokeBundleApiResponse, _>::default();
        reply.message.result = Some(w::BundleApiResult {
            status,
            body: Some(json(&mut reply, &route.body)?),
            prepared_event_offers: Vec::new(),
        });
        if (200..300).contains(&status) {
            let offers = offered
                .into_iter()
                .map(|event| {
                    let Event::Extension {
                        session, bundle, ..
                    } = &event
                    else {
                        return Err(ffi::STATUS_INVALID_ARGUMENT.into());
                    };
                    if bundle != &key.0 {
                        return Err(ffi::STATUS_PERMISSION_DENIED.into());
                    }
                    let session = session.to_string();
                    let encoded = encode_event(&mut reply, &event)?;
                    Ok((event, session, encoded))
                })
                .collect::<Result<Vec<_>>>()?;
            for (event, session, encoded) in offers {
                let token = state.id();
                state.prepared.insert(token, event);
                reply.message.prepared_events.push(h::PreparedEvent {
                    session,
                    event: Some(encoded),
                    capability: Some(w::PreparedEventCapability { token }),
                });
            }
        }
        Ok(reply)
    }

    async fn has_hook(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::HasHookRequest, AttachmentData>,
    ) -> Reply<h::HasHookResponse> {
        Ok(Packet::new(h::HasHookResponse {
            present: lock(&self.state).hooks.contains_key(&req.message.point),
        }))
    }

    async fn invoke_hook(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::InvokeHookRequest, AttachmentData>,
    ) -> Reply<h::InvokeHookResponse> {
        let mut reply = Packet::<h::InvokeHookResponse, _>::default();
        if let Some(output) = lock(&self.state).hooks.get(&req.message.point) {
            reply.message.output = Some(json(&mut reply, output)?);
        }
        Ok(reply)
    }
}

impl stream_governor::Handler<CallContext<'_>, AttachmentData> for TestHost {
    async fn configure(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ConfigureRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        let mut capacities = [0_u32; 3];
        for tier in &req.message.tiers {
            let depth = tier.min_depth as usize;
            if depth >= capacities.len()
                || capacities[depth] != 0
                || tier.capacity == 0
                || tier.reserved != tier.capacity
                || tier.max_depth != (depth < 2).then_some(tier.min_depth)
            {
                return Err(ffi::STATUS_INVALID_ARGUMENT.into());
            }
            capacities[depth] = tier.capacity;
        }
        if capacities.contains(&0)
            || capacities.into_iter().try_fold(0_u32, u32::checked_add)
                != Some(req.message.total_capacity)
        {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let mut state = lock(&self.state);
        if state.governor.is_some() {
            return Err(ffi::STATUS_ALREADY_EXISTS.into());
        }
        state.governor = Some(req.message);
        Ok(Packet::default())
    }
}

macro_rules! scripted_services {
    ($($service:ident),* $(,)?) => {
        $(impl $service::Handler<CallContext<'_>, AttachmentData> for TestHost {})*
    };
}
scripted_services!(
    turn_runner,
    model_caller,
    event_bus,
    catalog_reader,
    deadline_service,
    background_jobs,
    busy_leases,
    rewrite_host,
    tool_host,
    oauth_host
);
