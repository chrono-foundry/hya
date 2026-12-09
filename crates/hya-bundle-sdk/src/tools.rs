//! SDK-managed revision 2 tool submission, cancellation, and completion.
use std::future::Future;

use hya_native_v3_wire::panic::contain_future;
use tokio::task::JoinSet;

use crate::conduit::{Conduit, ConduitBatch, ConduitRecord, Conduits};
use crate::wire::{self as w, bundle as b, handshake::InterfaceGrant};
use crate::*;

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

pub_struct! {
    ToolRequest<'a> { message: b::ToolBatchItem, attachments: &'a [AttachmentData] };
    ToolOutput { bytes: Vec<u8>, opaque: bool, notices: w::NoticesPolicy };
}

type Ops = Arc<Mutex<HashMap<(u64, u64), CancellationToken>>>;
type Shared<T> = (
    Arc<T>,
    Arc<Vec<InterfaceGrant>>,
    Arc<Vec<AttachmentData>>,
    Arc<Conduits>,
);

/// One generation's revision 2 tool handler and active operation registry.
pub struct Tools<T>(Arc<T>, Ops);

impl<T: Tool> Tools<T> {
    /// Construct the tool handler for one loaded bundle generation.
    pub fn new(tool: T) -> Self {
        Self(Arc::new(tool), Arc::default())
    }
    /// Install the handler for all Tool exports in this generation.
    pub fn register<B: 'static>(router: &mut Router<B>, f: fn(&B) -> &Self) {
        crate::register_interface!(@field router, dispatch::bundle::tool, f);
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

rpc_impl!(dispatch::bundle::tool, Tools<T>, T: Tool {
    effects(self, _, r: b::EffectsRequest, o: b::EffectsResponse) => {
        let n = r.message.arguments.len();
        o.message = self.0.effects(r).await?;
        ok(n == o.message.footprints.len(), INVALID)?;
    };
    submit_batch(self, ctx, r: b::SubmitBatchRequest, _o: b::SubmitBatchResponse) => {
        let Transport::Native(host, conduits) = ctx.1 else { return Err(UNIMPL.into()); };
        let b::SubmitBatchRequest { handle, calls, completion_conduit: cid } = r.message;
        let mut uniq = HashSet::new();
        let all_ok = calls.iter().all(|c| c.context_token != 0 && uniq.insert(c.context_token));
        ok(cid != 0 && calls.len() <= 128 && all_ok, INVALID)?;
        let cancels: Vec<_> = {
            let mut a = lock(&self.1);
            ok(!uniq.iter().any(|&t| a.contains_key(&(cid, t))), EXISTS)?;
            calls.iter().map(|c| {
                let tok = CancellationToken::new();
                a.insert((cid, c.context_token), tok.clone());
                tok
            }).collect()
        };
        let guard = Batch(cid, Arc::clone(&self.1), uniq.into_iter().collect());
        let (g, atts) = (Arc::new(ctx.2.to_vec()), Arc::new(r.attachments));
        let sh = (Arc::clone(&self.0), g, atts, Arc::clone(conduits));
        tokio::spawn(run_batch(guard, cid, (host, ctx.0.encoding, handle), calls, cancels, sh));
    };
    cancel_batch(self, _, r: b::CancelBatchRequest, _o: w::Empty) => {
        let a = lock(&self.1);
        for c in &r.message.calls {
            if let Some(t) = a.get(&(r.message.completion_conduit, c.context_token)) { t.cancel(); }
        }
    };
});

async fn run_batch<T: Tool>(
    _guard: Batch,
    cid: u64,
    (host, enc, handle): (rt::Host, u32, u64),
    calls: Vec<b::ToolBatchItem>,
    cancels: Vec<CancellationToken>,
    (tool, grants, atts, conduits): Shared<T>,
) {
    let mut work = JoinSet::new();
    for (item, cancel) in calls.into_iter().zip(cancels) {
        let (tok, stg) = (item.context_token, item.staging_token);
        let hdr = mk_ctx(enc, item.deadline_mono_ns, item.budget_ns, tok);
        let (tool, grants) = (Arc::clone(&tool), Arc::clone(&grants));
        let (atts, cs) = (Arc::clone(&atts), Arc::clone(&conduits));
        work.spawn(async move {
            let c = CallContext(
                hdr,
                Transport::Native(host, &cs),
                &grants,
                cancel,
                stg,
                false,
            );
            let req = ToolRequest {
                message: item,
                attachments: &atts,
            };
            let fut = contain_future("native tool", async {
                ok(!c.3.is_cancelled(), CANCELLED)?;
                tool.execute(&c, handle, req).await
            });
            let res = fut.await.unwrap_or_else(|m| Err(err(INTERNAL, m)));
            let res = if c.3.is_cancelled() {
                Err(CANCELLED.into())
            } else {
                res
            };
            terminal(tok, res)
        });
    }
    let conduit = conduits.bind(cid);
    while let Some(res) = work.join_next().await {
        let mut batch = ConduitBatch::new();
        let mut next = Some(res);
        while let Some(r) = next {
            let Ok(rec) = r else {
                let _ = conduit.close();
                return;
            };
            batch.push_back(rec);
            next = work.try_join_next();
        }
        if deliver(&conduit, batch).await.is_err() {
            let _ = conduit.close();
            break;
        }
    }
}

/// Push terminals so that a record the host rejects, or that cannot be
/// buffered, fails only its own call. The host validates a whole batch before
/// consuming any record, so a rejected batch is retried one record at a time.
async fn deliver(conduit: &Conduit<'_>, mut batch: ConduitBatch) -> Res<()> {
    let rejected = |e: CallError| {
        if matches!(e.code, INVALID | EXHAUSTED) {
            Ok(())
        } else {
            Err(e)
        }
    };
    let Err(e) = conduit.push(&mut batch).await else {
        return Ok(());
    };
    rejected(e)?;
    let single = batch.len() == 1;
    for rec in batch {
        let id = rec.stream_id;
        if !single {
            match conduit.push(&mut ConduitBatch::from([rec])).await {
                Ok(_) => continue,
                Err(e) => rejected(e)?,
            }
        }
        // RESOURCE_EXHAUSTED on a terminal triggers leaf overload recovery.
        let e = err(PRECOND, "tool output exceeds completion record cap");
        conduit
            .push(&mut ConduitBatch::from([terminal(id, Err(e))]))
            .await?;
    }
    Ok(())
}

fn terminal(stream_id: u64, res: Res<ToolOutput>) -> ConduitRecord {
    use ffi::{MEDIA_JSON, MEDIA_OPAQUE};
    let (flags, seq, conflation_key, payload) = match res {
        Ok(o) => {
            let m = if o.opaque { MEDIA_OPAQUE } else { MEDIA_JSON };
            (OK, o.notices as u64, m as u64, o.bytes)
        }
        Err(e) => (e.code, 0, 0, e.message.into_bytes()),
    };
    ConduitRecord {
        kind: b::ToolCompletionRecord::Terminal as u32,
        flags,
        session_id: 1,
        stream_id,
        seq,
        conflation_key,
        payload,
    }
}
