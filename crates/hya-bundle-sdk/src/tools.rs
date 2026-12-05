//! SDK-managed revision 2 tool submission, cancellation, and completion.
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::{bundle_runtime as br, ffi, panic::contain_future};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::conduit::{ConduitBatch, ConduitRecord, Conduits};
use crate::entry::{Transport, error};
use crate::status::*;
use crate::wire::{self as w, bundle as b, handshake::InterfaceGrant};
use crate::{AttachmentData, CallContext as C, P, Packet, R, Res, Router, dispatch, lock, ok};

/// A revision 2 tool implementation run by the SDK with inherited authority.
pub trait Tool: Send + Sync + 'static {
    /// Compute effect footprints in the same order as the input arguments.
    fn effects(
        &self,
        req: P<b::EffectsRequest>,
    ) -> impl Future<Output = Res<b::EffectsResponse>> + Send;
    /// Execute one authorized tool call, stopping side effects on cancellation.
    fn execute(
        &self,
        ctx: &C<'_>,
        h: u64,
        req: ToolRequest<'_>,
    ) -> impl Future<Output = Res<ToolOutput>> + Send;
}

/// One invocation and its original record-local attachment table.
pub struct ToolRequest<'a> {
    /// Authorized invocation and its source operation.
    pub message: b::ToolBatchItem,
    /// Read-only source data shared by this submission's items.
    pub attachments: &'a [AttachmentData],
}

/// Terminal success payload. An error uses the `CallError` status and message.
pub struct ToolOutput {
    /// JSON output or opaque artifact bytes.
    pub bytes: Vec<u8>,
    /// Whether the output should be stored as a host artifact.
    pub opaque: bool,
    /// Per-call notices policy. Unspecified inherits the registration default.
    pub notices: w::NoticesPolicy,
}

type Ops = Arc<Mutex<HashMap<(u64, u64), CancellationToken>>>;
type SubmitReq = b::SubmitBatchRequest;
type SubmitRes = b::SubmitBatchResponse;

/// One generation's revision 2 tool handler and active operation registry.
pub struct Tools<T>(Arc<T>, Ops);

impl<T: Tool> Tools<T> {
    /// Construct the tool handler for one loaded bundle generation.
    pub fn new(tool: T) -> Self {
        Self(Arc::new(tool), Arc::default())
    }
    /// Install the handler for all Tool exports in this generation.
    pub fn register<B: 'static>(router: &mut Router<B>, f: fn(&B) -> &Self) {
        crate::reg_field!(router, dispatch::bundle::tool, f);
    }
}

struct Batch(u64, Ops, Vec<u64>);
impl Drop for Batch {
    fn drop(&mut self) {
        let mut a = lock(&self.1);
        for &t in &self.2 {
            a.remove(&(self.0, t));
        }
    }
}

impl<T: Tool> dispatch::bundle::tool::Handler<C<'_>, AttachmentData> for Tools<T> {
    async fn effects(&self, _: &C<'_>, r: P<b::EffectsRequest>) -> R<b::EffectsResponse> {
        let n = r.message.arguments.len();
        let reply = self.0.effects(r).await?;
        ok(n == reply.footprints.len(), STATUS_INVALID_ARGUMENT)?;
        Ok(Packet::new(reply))
    }
    async fn submit_batch(&self, ctx: &C<'_>, r: P<SubmitReq>) -> R<SubmitRes> {
        let Transport::Native(host, conduits) = ctx.transport else {
            return Err(STATUS_UNIMPLEMENTED.into());
        };
        let (handle, calls, cid) = (
            r.message.handle,
            r.message.calls,
            r.message.completion_conduit,
        );
        let mut uniq = HashSet::new();
        let all_ok = calls
            .iter()
            .all(|c| c.context_token != 0 && uniq.insert(c.context_token));
        ok(
            cid != 0 && calls.len() <= 128 && all_ok,
            STATUS_INVALID_ARGUMENT,
        )?;
        let active = Arc::clone(&self.1);
        let cancels: Vec<_> = {
            let mut a = lock(&active);
            let dup = uniq.iter().any(|&t| a.contains_key(&(cid, t)));
            ok(!dup, STATUS_ALREADY_EXISTS)?;
            let mut out = Vec::with_capacity(calls.len());
            for c in &calls {
                let tok = CancellationToken::new();
                a.insert((cid, c.context_token), tok.clone());
                out.push(tok);
            }
            out
        };
        let guard = Batch(cid, active, uniq.into_iter().collect());
        let env = Env {
            host,
            base: ctx.header,
            handle,
            tool: Arc::clone(&self.0),
            grants: Arc::new(ctx.grants.to_vec()),
            atts: Arc::new(r.attachments),
            conduits: Arc::clone(conduits),
        };
        tokio::spawn(run_batch(guard, cid, calls, cancels, env));
        Ok(Packet::default())
    }
    async fn cancel_batch(&self, _: &C<'_>, r: P<b::CancelBatchRequest>) -> R<w::Empty> {
        let a = lock(&self.1);
        for c in &r.message.calls {
            if let Some(t) = a.get(&(r.message.completion_conduit, c.context_token)) {
                t.cancel();
            }
        }
        Ok(Packet::default())
    }
}

struct Env<T> {
    host: br::Host,
    base: br::Context,
    handle: u64,
    tool: Arc<T>,
    grants: Arc<Vec<InterfaceGrant>>,
    atts: Arc<Vec<AttachmentData>>,
    conduits: Arc<Conduits>,
}

async fn run_batch<T: Tool>(
    _guard: Batch,
    cid: u64,
    calls: Vec<b::ToolBatchItem>,
    cancels: Vec<CancellationToken>,
    env: Env<T>,
) {
    let mut work = JoinSet::new();
    let conduits = Arc::clone(&env.conduits);
    for (item, cancel) in calls.into_iter().zip(cancels) {
        let (tok, stg) = (item.context_token, item.staging_token);
        let hdr = br::Context {
            context_token: tok,
            deadline_mono_ns: item.deadline_mono_ns,
            budget_ns: item.budget_ns,
            ..env.base
        };
        let (host, handle) = (env.host, env.handle);
        let (tool, grants) = (Arc::clone(&env.tool), Arc::clone(&env.grants));
        let (atts, cs) = (Arc::clone(&env.atts), Arc::clone(&env.conduits));
        work.spawn(async move {
            let tr = Transport::Native(host, &cs);
            let c = C::new(hdr, tr, &grants, cancel, stg, false);
            let req = ToolRequest {
                message: item,
                attachments: &atts,
            };
            let res = contain_future("native tool", async {
                ok(!c.cancellation.is_cancelled(), STATUS_CANCELLED)?;
                tool.execute(&c, handle, req).await
            })
            .await
            .unwrap_or_else(|m| Err(error(STATUS_INTERNAL, m)));
            let res = if c.cancellation.is_cancelled() {
                Err(STATUS_CANCELLED.into())
            } else {
                res
            };
            terminal(tok, res)
        });
    }
    let conduit = conduits.bind(cid);
    while let Some(res) = work.join_next().await {
        let Ok(rec) = res else {
            let _ = conduit.close();
            break;
        };
        let mut batch = ConduitBatch::from([rec]);
        while let Some(res) = work.try_join_next() {
            let Ok(rec) = res else {
                let _ = conduit.close();
                return;
            };
            batch.push_back(rec);
        }
        if conduit.push(&mut batch).await.is_err() {
            let _ = conduit.close();
            break;
        }
    }
}

fn terminal(stream_id: u64, result: Res<ToolOutput>) -> ConduitRecord {
    let (flags, seq, conflation_key, payload) = match result {
        Ok(o) => {
            let media = if o.opaque {
                ffi::MEDIA_OPAQUE
            } else {
                ffi::MEDIA_JSON
            };
            (STATUS_OK, o.notices as u64, media as u64, o.bytes)
        }
        Err(e) => (e.code, 0, 0, e.message.into_bytes()),
    };
    let kind = b::ToolCompletionRecord::Terminal as u32;
    ConduitRecord {
        kind,
        flags,
        session_id: 1,
        stream_id,
        seq,
        conflation_key,
        payload,
    }
}
