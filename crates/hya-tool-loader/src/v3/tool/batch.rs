use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, OnceLock};

use futures::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use hya_native_v3_wire::ffi::*;
use hya_native_v3_wire::rpc::{CallError, Packet};
use hya_native_v3_wire::{dispatch::bundle::tool, wire::bundle as b};
use hya_tool::{Notices, ToolError};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::super::conduit::{Conduit, ConduitItem};
use super::super::control::{Controls, Scope};
use super::super::rpc::lock;
use super::super::{Attachment, CallOptions, Slab, V3Client};
use super::{ToolScope, apply_notices, call_error};

pub(super) const MAX_CALLS: usize = 128;
const COMPLETION_BYTES: u64 = 16 * 1024 * 1024;
const TERMINAL: u32 = b::ToolCompletionRecord::Terminal as u32;

pub(super) struct Pending {
    pub client: V3Client,
    pub handle: u64,
    pub encoding: u32,
    pub item: b::ToolBatchItem,
    pub attachment: Attachment,
    pub context: Scope,
    pub scope: Arc<ToolScope>,
    pub notices: Option<Arc<OnceLock<Notices>>>,
    pub static_notices: Notices,
    pub send: oneshot::Sender<Result<Value, ToolError>>,
    pub _task: Option<TaskTrackerToken>,
}

struct Active {
    source: String,
    scope: Arc<ToolScope>,
    notices: Option<Arc<OnceLock<Notices>>>,
    static_notices: Notices,
    send: oneshot::Sender<Result<Value, ToolError>>,
    _task: Option<TaskTrackerToken>,
}

impl Active {
    async fn complete(self, result: Result<Value, ToolError>) {
        self.scope.expired.cancel();
        self.scope.reverse_calls.close();
        self.scope.reverse_calls.wait().await;
        self.scope.effects.lock().await.held.clear();
        let _ = self.send.send(result);
    }
}

struct ScopedCalls {
    controls: Arc<Controls>,
    calls: HashMap<u64, Active>,
}

impl ScopedCalls {
    fn remove(&mut self, token: u64) -> Option<Active> {
        let call = self.calls.remove(&token)?;
        call.scope.expired.cancel();
        lock(&self.controls.scopes).remove(&token);
        Some(call)
    }
}

impl Drop for ScopedCalls {
    fn drop(&mut self) {
        let mut scopes = lock(&self.controls.scopes);
        for (&token, call) in &self.calls {
            call.scope.expired.cancel();
            scopes.remove(&token);
        }
    }
}

pub(super) fn dispatch(calls: Vec<Pending>) {
    let mut calls = calls.into_iter();
    loop {
        let batch: Vec<_> = calls.by_ref().take(MAX_CALLS).collect();
        if batch.is_empty() {
            break;
        }
        tokio::spawn(run(batch));
    }
}

async fn run(pending: Vec<Pending>) {
    let client = pending[0].client.clone();
    let handle = pending[0].handle;
    let options = options(pending[0].encoding);
    let mut calls = ScopedCalls {
        controls: client.outbound.controls.clone(),
        calls: HashMap::new(),
    };
    let result = transport(&client, options, handle, pending, &mut calls).await;
    if let Err(error) = result {
        let active = std::mem::take(&mut calls.calls);
        for (token, call) in active {
            lock(&calls.controls.scopes).remove(&token);
            let error = if call.scope.ctx.cancel.is_cancelled() {
                ToolError::Cancelled
            } else {
                ToolError::Other(error.to_string())
            };
            call.complete(Err(error)).await;
        }
    }
}

async fn transport(
    client: &V3Client,
    options: CallOptions,
    handle: u64,
    pending: Vec<Pending>,
    calls: &mut ScopedCalls,
) -> Result<(), CallError> {
    let mut packet = Packet::new(b::SubmitBatchRequest {
        handle,
        calls: Vec::with_capacity(pending.len()),
        completion_conduit: 0,
    });
    let mut cancelled = FuturesUnordered::new();
    {
        let mut scopes = lock(&calls.controls.scopes);
        for Pending {
            item,
            attachment,
            context,
            scope,
            notices,
            static_notices,
            send,
            _task,
            ..
        } in pending
        {
            if scope.ctx.cancel.is_cancelled() {
                let _ = send.send(Err(ToolError::Cancelled));
                continue;
            }
            let mut item = item;
            let Some(invocation) = item.call.as_mut() else {
                unreachable!("batched items carry their tool invocation");
            };
            invocation.arguments = Some(packet.attach(attachment)?);
            let source = invocation.call_id.clone();
            let token = item.context_token;
            let cancel = scope.ctx.cancel.clone();
            let expired = scope.expired.clone();
            cancelled.push(async move {
                tokio::select! {
                    biased;
                    () = expired.cancelled() => None,
                    () = cancel.cancelled() => Some(token),
                }
            });
            packet.message.calls.push(item);
            scopes.insert(token, context);
            calls.calls.insert(
                token,
                Active {
                    source,
                    scope,
                    notices,
                    static_notices,
                    send,
                    _task,
                },
            );
        }
    }
    if calls.calls.is_empty() {
        return Ok(());
    }
    let conduit = open(client)?;
    packet.message.completion_conduit = conduit.id;
    let _: Packet<b::SubmitBatchResponse, _> =
        client.call(tool::SUBMIT_BATCH, options, packet).await?;
    client.outbound.tool_metrics.submits.fetch_add(1, Relaxed);
    let mut cancellation_requests = FuturesUnordered::new();
    let mut cleanup = FuturesUnordered::new();
    let result: Result<(), CallError> = async {
    while !calls.calls.is_empty() {
        tokio::select! {
            biased;
            result = conduit.wait_readable(0) => {
                result?;
                let records = conduit.drain_batch(0, MAX_CALLS)?;
                if !records.is_empty() {
                    client.outbound.tool_metrics.drains.fetch_add(1, Relaxed);
                }
                for record in records {
                    if record.header.kind != TERMINAL || record.header.session_id != 1 {
                        return Err(STATUS_INVALID_ARGUMENT.into());
                    }
                    let call = calls.remove(record.header.stream_id).ok_or(STATUS_INVALID_ARGUMENT)?;
                    cleanup.push(async move {
                        let result = output(&call, record).await;
                        call.complete(result).await;
                    });
                }
            }
            Some(token) = cancelled.next() => {
                let mut tokens = vec![token];
                while let Some(Some(token)) = cancelled.next().now_or_never() {
                    tokens.push(token);
                }
                let items: Vec<_> = tokens.into_iter().flatten().filter_map(|token| {
                    let call = calls.calls.get(&token)?;
                    call.scope.expired.cancel();
                    Some(b::CancelledCall { call_id: call.source.clone(), context_token: token })
                }).collect();
                if !items.is_empty() {
                    cancellation_requests.push(client.call(tool::CANCEL_BATCH, options, Packet::new(b::CancelBatchRequest {
                        handle,
                        completion_conduit: conduit.id,
                        calls: items,
                    })));
                }
            }
            Some(result) = cancellation_requests.next() => {
                result?;
                client.outbound.tool_metrics.cancels.fetch_add(1, Relaxed);
            }
            Some(()) = cleanup.next() => {}
        }
    }
    while let Some(result) = cancellation_requests.next().await {
        result?;
        client.outbound.tool_metrics.cancels.fetch_add(1, Relaxed);
    }
    Ok(())
    }.await;
    while cleanup.next().await.is_some() {}
    result
}

fn open(client: &V3Client) -> Result<Conduit, CallError> {
    let handle = client.outbound.conduits.open(
        ConduitConfig {
            struct_size: size_of::<ConduitConfig>() as u32,
            direction: BUNDLE_TO_HOST,
            delivery_class: DELIVERY_LOSSLESS_ORDERED,
            record_kind: TERMINAL,
            session_byte_cap: COMPLETION_BYTES,
            global_byte_cap: COMPLETION_BYTES * 2,
            session_record_cap: MAX_CALLS,
            global_record_cap: MAX_CALLS * 2,
        },
        &client.outbound.runtime,
    )?;
    Ok(client.take_conduit(handle)?)
}

async fn output(call: &Active, record: ConduitItem) -> Result<Value, ToolError> {
    let payload = record.payload.as_ref().map_or(&[][..], Slab::bytes);
    if record.header.flags != STATUS_OK {
        return Err(call_error(CallError {
            code: record.header.flags,
            message: String::from_utf8_lossy(payload).into_owned(),
            detail: vec![],
        }));
    }
    let policy =
        i32::try_from(record.header.seq).map_err(|_| call_error(STATUS_INVALID_ARGUMENT.into()))?;
    apply_notices(policy, call.static_notices, call.notices.as_deref()).map_err(call_error)?;
    match record.header.conflation_key {
        media if media == u64::from(MEDIA_JSON) => serde_json::from_slice(payload)
            .map_err(|err| ToolError::Other(format!("invalid tool output JSON: {err}"))),
        media if media == u64::from(MEDIA_OPAQUE) => {
            let workdir = call.scope.ctx.workdir.clone();
            let store = call.scope.ctx.artifacts.store(&workdir);
            let name = call.scope.name.clone();
            let slab = record
                .payload
                .ok_or_else(|| call_error(STATUS_INVALID_ARGUMENT.into()))?;
            let meta = tokio::task::spawn_blocking(move || {
                store.store(&name, "application/octet-stream", slab.bytes())
            })
            .await
            .map_err(|err| ToolError::Other(err.to_string()))?
            .map_err(|err| ToolError::Other(err.to_string()))?;
            Ok(serde_json::json!({"uri": meta.handle()}))
        }
        _ => Err(call_error(STATUS_INVALID_ARGUMENT.into())),
    }
}

pub(super) fn options(encoding: u32) -> CallOptions {
    CallOptions {
        interface_id: tool::ID,
        method_id: 0,
        encoding,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: 0,
    }
}

/// Counters for the native tool transport in one generation.
#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ToolBatchMetrics {
    /// Effects requests sent.
    pub effects: u64,
    /// Batch submissions acknowledged.
    pub submits: u64,
    /// Nonempty host completion drains.
    pub drains: u64,
    /// CancelBatch requests acknowledged.
    pub cancels: u64,
    /// Argument attachments encoded from a host JSON value.
    pub argument_encodes: u64,
}

#[derive(Default)]
pub(in crate::tool_loader::v3) struct Metrics {
    pub effects: std::sync::atomic::AtomicU64,
    pub submits: std::sync::atomic::AtomicU64,
    pub drains: std::sync::atomic::AtomicU64,
    pub cancels: std::sync::atomic::AtomicU64,
    pub argument_encodes: std::sync::atomic::AtomicU64,
}

impl Metrics {
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> ToolBatchMetrics {
        ToolBatchMetrics {
            effects: self.effects.load(Relaxed),
            submits: self.submits.load(Relaxed),
            drains: self.drains.load(Relaxed),
            cancels: self.cancels.load(Relaxed),
            argument_encodes: self.argument_encodes.load(Relaxed),
        }
    }
}
