//! SDK-managed revision 2 tool submission, cancellation, and completion.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::{bundle_runtime, ffi, panic::contain_future};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::conduit::{ConduitBatch, ConduitRecord};
use crate::entry::{Result, Transport, error};
use crate::wire::{self as w, bundle as b};
use crate::{AttachmentData, CallContext, Packet, Router, dispatch, lock};

/// A revision 2 tool implementation. The SDK runs authorized items using
/// each item's inherited authority and publishes one terminal result per item.
pub trait Tool: Send + Sync + 'static {
    /// Compute effect footprints in the same order as the input arguments.
    fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> impl Future<Output = Result<b::EffectsResponse>> + Send;

    /// Execute one authorized tool call. Observe the context's cancellation
    /// token, stop side effects on cancellation, and return promptly.
    fn execute(
        &self,
        context: &CallContext<'_>,
        handle: u64,
        request: ToolRequest<'_>,
    ) -> impl Future<Output = Result<ToolOutput>> + Send;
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

type Operations = Arc<Mutex<HashMap<(u64, u64), CancellationToken>>>;

/// One generation's revision 2 tool handler and active operation registry.
pub struct Tools<T> {
    tool: Arc<T>,
    active: Operations,
}

impl<T: Tool> Tools<T> {
    /// Construct the tool handler for one loaded bundle generation.
    pub fn new(tool: T) -> Self {
        Self {
            tool: Arc::new(tool),
            active: Arc::default(),
        }
    }

    /// Install the handler for all Tool exports in this generation.
    pub fn register<B: 'static>(router: &mut Router<B>, tools: fn(&B) -> &Self) {
        use dispatch::bundle::tool;
        router.register(tool::ID, move |bundle, context, request, packet| {
            let method = request.method;
            let encoding = request.context.encoding;
            Box::pin(tool::dispatch(
                tools(bundle),
                context,
                tool::REVISION,
                method,
                encoding,
                packet,
            ))
        });
    }
}

struct Batch {
    conduit: u64,
    active: Operations,
    tokens: Vec<u64>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        let mut active = lock(&self.active);
        for token in &self.tokens {
            active.remove(&(self.conduit, *token));
        }
    }
}

impl<T: Tool> dispatch::bundle::tool::Handler<CallContext<'_>, AttachmentData> for Tools<T> {
    async fn effects(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<Packet<b::EffectsResponse, AttachmentData>> {
        let count = request.message.arguments.len();
        let reply = self.tool.effects(request).await?;
        if count != reply.footprints.len() {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        Ok(Packet::new(reply))
    }

    async fn submit_batch(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::SubmitBatchRequest, AttachmentData>,
    ) -> Result<Packet<b::SubmitBatchResponse, AttachmentData>> {
        let header = context.header;
        let Transport::Native { host, conduits } = context.transport else {
            return Err(ffi::STATUS_UNIMPLEMENTED.into());
        };
        let b::SubmitBatchRequest {
            handle,
            calls,
            completion_conduit,
        } = request.message;
        if completion_conduit == 0 || calls.len() > 128 {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let mut unique = HashSet::new();
        if calls
            .iter()
            .any(|item| item.context_token == 0 || !unique.insert(item.context_token))
        {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let attachments = Arc::new(request.attachments);
        let grants = Arc::new(context.grants.to_vec());
        let conduits = Arc::clone(conduits);
        let tool = Arc::clone(&self.tool);
        let active = Arc::clone(&self.active);
        let cancellations = {
            let mut active = lock(&active);
            if unique
                .iter()
                .any(|token| active.contains_key(&(completion_conduit, *token)))
            {
                return Err(ffi::STATUS_ALREADY_EXISTS.into());
            }
            calls
                .iter()
                .map(|item| {
                    let cancel = CancellationToken::new();
                    active.insert((completion_conduit, item.context_token), cancel.clone());
                    cancel
                })
                .collect::<Vec<_>>()
        };
        let guard = Batch {
            conduit: completion_conduit,
            active,
            tokens: unique.into_iter().collect(),
        };
        tokio::spawn(async move {
            let _guard = guard;
            let mut work = JoinSet::new();
            for (item, cancellation) in calls.into_iter().zip(cancellations) {
                let token = item.context_token;
                let header = bundle_runtime::Context {
                    context_token: token,
                    deadline_mono_ns: item.deadline_mono_ns,
                    budget_ns: item.budget_ns,
                    ..header
                };
                let staging_token = item.staging_token;
                let tool = Arc::clone(&tool);
                let grants = Arc::clone(&grants);
                let attachments = Arc::clone(&attachments);
                let conduits = Arc::clone(&conduits);
                work.spawn(async move {
                    let context = CallContext {
                        header,
                        transport: Transport::Native {
                            host,
                            conduits: &conduits,
                        },
                        grants: &grants,
                        cancellation,
                        staging_token,
                        may_start_service: false,
                    };
                    let result = contain_future("native tool", async {
                        if context.cancellation.is_cancelled() {
                            return Err(ffi::STATUS_CANCELLED.into());
                        }
                        // Each item retains the submit packet's reference table.
                        let request = ToolRequest {
                            message: item,
                            attachments: &attachments,
                        };
                        tool.execute(&context, handle, request).await
                    })
                    .await
                    .unwrap_or_else(|message| Err(error(ffi::STATUS_INTERNAL, message)));
                    let result = if context.cancellation.is_cancelled() {
                        Err(ffi::STATUS_CANCELLED.into())
                    } else {
                        result
                    };
                    terminal(token, result)
                });
            }
            let conduit = conduits.bind(completion_conduit);
            while let Some(result) = work.join_next().await {
                let Ok(record) = result else {
                    let _ = conduit.close();
                    break;
                };
                let mut batch = ConduitBatch::from([record]);
                while let Some(result) = work.try_join_next() {
                    let Ok(record) = result else {
                        let _ = conduit.close();
                        return;
                    };
                    batch.push_back(record);
                }
                if conduit.push(&mut batch).await.is_err() {
                    let _ = conduit.close();
                    break;
                }
            }
        });
        Ok(Packet::default())
    }

    async fn cancel_batch(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::CancelBatchRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>> {
        let active = lock(&self.active);
        for item in &request.message.calls {
            if let Some(cancel) =
                active.get(&(request.message.completion_conduit, item.context_token))
            {
                cancel.cancel();
            }
        }
        Ok(Packet::default())
    }
}

fn terminal(token: u64, result: Result<ToolOutput>) -> ConduitRecord {
    let (flags, seq, conflation_key, payload) = match result {
        Ok(output) => (
            ffi::STATUS_OK,
            output.notices as u64,
            if output.opaque {
                ffi::MEDIA_OPAQUE
            } else {
                ffi::MEDIA_JSON
            } as u64,
            output.bytes,
        ),
        Err(error) => (error.code, 0, 0, error.message.into_bytes()),
    };
    ConduitRecord {
        kind: b::ToolCompletionRecord::Terminal as u32,
        flags,
        session_id: 1,
        stream_id: token,
        seq,
        conflation_key,
        payload,
    }
}
