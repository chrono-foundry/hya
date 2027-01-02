//! A service owns accepted streams after the opening RPC returns. Workers
//! have bounded admission and release each pair of conduits before reuse.
#[derive(Default)]
pub(super) struct Decisions(std::sync::Mutex<Workers>);
use hya_bus::bus::{AcceptBusStreamRequest, MountBuilder, Spec};
use hya_bus::dispatch::bundle::service;
use hya_bus::engine_stream::context;
use hya_bus::status::*;
use hya_bus::wire::{
    Empty, bundle as b,
    handshake::{DescribeResponse, Export},
};
use hya_bus::{AttachmentData, CallContext, CallError, Packet, ServiceTask};
use std::sync::Arc;
use tokio::sync::mpsc;

#[path = "context_builder.rs"]
mod context_builder;

const RECORDS: u64 = 2;
const CONTEXT: u64 = 3;
const PLAN: u64 = 5;
const TOOLS: u64 = 9;
pub(super) const BAD_ECHO: u64 = 99;

fn records() -> Spec {
    Spec {
        namespace: "engine.test".into(),
        operation: "records".into(),
        major: 1,
        revision: 1,
        schema_sha256: vec![7; 32],
    }
}

#[derive(Default)]
struct Workers {
    jobs: Option<mpsc::Sender<AcceptBusStreamRequest>>,
    tasks: Vec<ServiceTask>,
}

pub(super) fn describe(desc: &mut DescribeResponse) {
    desc.exports.push(Export {
        interface: "hya.native.v3.bundle.Service".into(),
        interface_id: service::ID,
        revision: service::REVISION,
        handle: 100,
        name: "decisions".into(),
        ..Default::default()
    });
    hya_bus::mount(
        desc,
        MountBuilder::exclusive("engine.tools/select", TOOLS)
            .contract(hya_bus::engine::tools_select())
            .pure_mode()
            .needs_start()
            .with_streams(),
    );
    hya_bus::mount(
        desc,
        MountBuilder::exclusive("engine.compaction/plan", PLAN)
            .contract(hya_bus::engine::compaction_plan())
            .pure_mode()
            .needs_start()
            .with_streams(),
    );
    hya_bus::mount(
        desc,
        MountBuilder::exclusive("engine.context/build", CONTEXT)
            .contract(hya_bus::engine::context_build())
            .pure_mode()
            .needs_start()
            .with_streams(),
    );
    hya_bus::mount(
        desc,
        MountBuilder::exclusive("engine.test/bad_echo", BAD_ECHO)
            .contract(Spec {
                operation: "bad_echo".into(),
                ..records()
            })
            .pure_mode()
            .with_streams(),
    );
    hya_bus::mount(
        desc,
        MountBuilder::exclusive("engine.test/records", RECORDS)
            .contract(records())
            .pure_mode()
            .needs_start()
            .with_streams(),
    );
}

impl Decisions {
    fn workers(&self) -> std::sync::MutexGuard<'_, Workers> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn accept(&self, req: AcceptBusStreamRequest) -> Result<(), CallError> {
        if req.mount_point.is_some()
            || req.stack_cursor != 0
            || !req.metadata.is_empty()
            || req.recv_conduit.is_none()
            || req.send_conduit.is_none()
            || req.exact
                != Some(match req.handle {
                    RECORDS => records(),
                    CONTEXT => hya_bus::engine::context_build(),
                    TOOLS => hya_bus::engine::tools_select(),
                    PLAN => hya_bus::engine::compaction_plan(),
                    _ => return Err(STATUS_INVALID_ARGUMENT.into()),
                })
        {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        self.workers()
            .jobs
            .as_ref()
            .ok_or(STATUS_UNAVAILABLE)?
            .try_send(req)
            .map_err(|_| STATUS_RESOURCE_EXHAUSTED.into())
    }
}

async fn serve(
    ctx: &CallContext<'_>,
    req: AcceptBusStreamRequest,
    cache: &context::Cache,
) -> Result<(), CallError> {
    if req.handle == TOOLS {
        let io = hya_bus::engine_stream::DecisionStream::new(ctx, &req)?;
        return hya_bus::engine_stream::serve_tools(io, |input| {
            super::tool_selection::select(input, true)
        })
        .await;
    }
    if req.handle == PLAN {
        let io = hya_bus::engine_stream::DecisionStream::new(ctx, &req)?;
        return hya_bus::engine_stream::compaction::serve(io, super::fold_planner::plan).await;
    }
    if req.handle == CONTEXT {
        let io = hya_bus::engine_stream::DecisionStream::new(ctx, &req)?;
        return context::serve(io, cache, context_builder::build).await;
    }
    let recv = ctx.conduit(req.recv_conduit.ok_or(STATUS_INVALID_ARGUMENT)?.id)?;
    let send = ctx.conduit(req.send_conduit.ok_or(STATUS_INVALID_ARGUMENT)?.id)?;
    let mut held = hya_bus::conduit::ConduitBatch::new();
    let mut next = 1;
    while let Ok(mut batch) = recv.read(0, 8).await {
        for record in &mut batch {
            if record.seq != next
                || record.stream_id != req.stream_id
                || record.session_id != 1
                || record.kind != 1
            {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            next += 1;
            match record.payload.as_slice() {
                b"wrong-seq" => record.seq += 1,
                b"early" => {
                    send.close()?;
                    return Ok(());
                }
                b"delay" => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                _ => {}
            }
        }
        if !held.is_empty()
            || batch
                .front()
                .is_some_and(|r| r.payload.starts_with(b"\xfe\x05\0\0\0frame"))
        {
            if held.is_empty()
                && !batch.front().is_some_and(|r| {
                    r.payload.len() == 65536
                        && r.payload[10..15] == [1, 0, 0, 0, 0]
                        && r.payload[15] == 2
                        && r.payload[65534] == 3
                })
            {
                send.close()?;
                return Ok(());
            }
            held.append(&mut batch);
            if held
                .back()
                .is_some_and(|r| r.payload.ends_with(b"\xff\0\0\0\0"))
            {
                send.push(&mut held).await?;
                send.close()?;
                return Ok(());
            }
        } else {
            send.push(&mut batch).await?;
        }
    }
    send.close()?;
    Ok(())
}

impl service::Handler<CallContext<'_>, AttachmentData> for Decisions {
    async fn start(
        &self,
        ctx: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<Empty, AttachmentData>, CallError> {
        let (tx, rx) = mpsc::channel(8);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let (cache, expiry) = context::Cache::start(ctx)?;
        self.workers().tasks.push(expiry);
        for _ in 0..4 {
            let cache = cache.clone();
            let rx = rx.clone();
            self.workers().tasks.push(ctx.spawn_service(move |ctx| {
                Box::pin(async move {
                    loop {
                        let job = tokio::select! {
                            () = ctx.cancellation().cancelled() => return Ok(()),
                            job = async { rx.lock().await.recv().await } => job,
                        };
                        let Some(job) = job else { return Ok(()) };
                        tokio::select! {
                            () = ctx.cancellation().cancelled() => return Ok(()),
                            _ = serve(ctx, job, &cache) => {}
                        }
                    }
                })
            })?);
        }
        self.workers().jobs = Some(tx);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<Empty, AttachmentData>, CallError> {
        let workers = std::mem::take(&mut *self.workers());
        drop(workers.jobs);
        for task in workers.tasks {
            task.stop().await?;
        }
        Ok(Packet::default())
    }
}
