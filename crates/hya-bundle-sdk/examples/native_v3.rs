//! A Rust bundle for the loader's cross-compiler ABI v3 conformance profile.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use hya_bundle_sdk::ServiceTask;
use hya_bundle_sdk::conduit::{
    BUNDLE_TO_HOST, ConduitBatch, ConduitConfig, ConduitRecord, DELIVERY_LOSSLESS_ORDERED,
    HOST_TO_BUNDLE,
};
use hya_bundle_sdk::dispatch::bundle::{service, tool};
use hya_bundle_sdk::dispatch::host::session_store;
use hya_bundle_sdk::status::*;
use hya_bundle_sdk::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bundle_sdk::wire::bundle as b;
use hya_bundle_sdk::wire::handshake::{
    DescribeResponse, Export, InterfaceRequirement, Registration, registration::Descriptor,
};
use hya_bundle_sdk::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, wire};
use tokio_util::sync::CancellationToken;

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

const STREAM_HANDLE: u64 = 2;
const CONDUIT_BYTES: &[u8] = b"\xff\0\xc0";

#[derive(Default)]
struct WaitSlot {
    token: Option<CancellationToken>,
    pending_cancel: bool,
}

struct Example {
    worker: Mutex<Option<ServiceTask>>,
    busy: AtomicBool,
    waiting: Mutex<WaitSlot>,
    stream_released: AtomicBool,
    managed: Tools<Managed>,
}

impl BundleAuthor for Example {
    fn new() -> Self {
        Self {
            worker: Mutex::default(),
            busy: AtomicBool::new(false),
            waiting: Mutex::default(),
            stream_released: AtomicBool::new(false),
            managed: Tools::new(Managed),
        }
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            requires: vec![InterfaceRequirement {
                interface: "hya.native.v3.host.SessionStore".into(),
                min_revision: 1,
                min_host_release: None,
            }],
            exports: vec![
                Export {
                    interface: "hya.native.v3.bundle.Service".into(),
                    interface_id: service::ID,
                    revision: 1,
                    handle: u64::MAX,
                    name: "example".into(),
                    ..Default::default()
                },
                Export {
                    interface: "hya.conformance.Stream".into(),
                    interface_id: 4096,
                    revision: 1,
                    handle: STREAM_HANDLE,
                    name: "counted".into(),
                    ..Default::default()
                },
            ],
            registrations: [(3, "conformance", false), (4, "managed", true)]
                .into_iter()
                .map(|(handle, name, conduit_completions)| Registration {
                    handle,
                    interface_id: tool::ID,
                    descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                        schema: Some(wire::ToolSchema {
                            name: name.into(),
                            ..Default::default()
                        }),
                        conduit_completions,
                        ..Default::default()
                    })),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn release_handles(&self, handles: &[u64]) {
        if handles.contains(&STREAM_HANDLE) {
            self.stream_released.store(true, Ordering::Release);
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bundle_sdk::register_interface!(router, service);
        hya_bundle_sdk::register_interface!(router, tool);
        router.register(4096, |bundle, context, request, packet| {
            let method = request.method;
            let encoding = request.context.encoding;
            Box::pin(async move {
                match method {
                    1 => {
                        let req = packet.decode::<b::ExportRef>(encoding)?;
                        if req.message.handle != STREAM_HANDLE
                            || bundle.stream_released.load(Ordering::Acquire)
                        {
                            return Err(STATUS_NOT_FOUND.into());
                        }
                        if encoding == wire::Encoding::Protojson as u32 {
                            request.frame(2, br#"{"items":[1,2]}"#).await?;
                            request.frame(2, br#"{"items":[3,4]}"#).await?;
                        } else {
                            request.frame(2, &[0x0a, 0x02, 1, 2]).await?;
                            request.frame(2, &[0x0a, 0x02, 3, 4]).await?;
                        }
                        Ok(Packet::default())
                    }
                    2 => {
                        let fence = packet.decode::<wire::SessionFence>(encoding)?.message;
                        Packet::new(fence).encode(encoding)
                    }
                    3 | 4 => {
                        let req = packet.decode::<b::ExportRef>(encoding)?;
                        if req.message.handle != STREAM_HANDLE
                            || bundle.stream_released.load(Ordering::Acquire)
                        {
                            return Err(STATUS_NOT_FOUND.into());
                        }
                        let direction = if method == 3 {
                            BUNDLE_TO_HOST
                        } else {
                            HOST_TO_BUNDLE
                        };
                        let conduit = context.open_conduit(ConduitConfig {
                            direction,
                            delivery_class: DELIVERY_LOSSLESS_ORDERED,
                            record_kind: 1,
                            session_byte_cap: 1024,
                            global_byte_cap: 2048,
                            session_record_cap: 2,
                            global_record_cap: 4,
                        })?;
                        if method == 3 {
                            let mut batch = ConduitBatch::from([
                                ConduitRecord {
                                    kind: 1,
                                    session_id: 1,
                                    seq: u64::MAX - 1,
                                    payload: CONDUIT_BYTES.to_vec(),
                                    ..Default::default()
                                },
                                ConduitRecord {
                                    kind: 1,
                                    session_id: 1,
                                    seq: u64::MAX,
                                    ..Default::default()
                                },
                            ]);
                            conduit.push(&mut batch).await?;
                        }
                        Packet::new(wire::ConduitRef {
                            id: conduit.id(),
                            ..Default::default()
                        })
                        .encode(encoding)
                    }
                    5 => {
                        let req = packet.decode::<wire::ConduitRef>(encoding)?.message;
                        let conduit = context.conduit(req.id)?;
                        let items = conduit.read(1, 2).await?;
                        if items.len() != 2
                            || items[0].payload != CONDUIT_BYTES
                            || items[0].seq != u64::MAX - 1
                            || items[1].seq != u64::MAX
                            || !items[1].payload.is_empty()
                        {
                            return Err(STATUS_DATA_LOSS.into());
                        }
                        conduit.close()?;
                        Packet::new(wire::Empty {}).encode(encoding)
                    }
                    6 => {
                        let req = packet.decode::<wire::ConduitRef>(encoding)?.message;
                        context.conduit(req.id)?.close()?;
                        Packet::new(wire::Empty {}).encode(encoding)
                    }
                    _ => Err(STATUS_UNIMPLEMENTED.into()),
                }
            })
        });
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn start(
        &self,
        context: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<wire::Empty> {
        let worker = context.spawn_service(|worker| {
            Box::pin(async {
                worker.cancellation().cancelled().await;
                Ok(())
            })
        })?;
        *self.worker.lock().map_err(|_| STATUS_INTERNAL)? = Some(worker);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Reply<wire::Empty> {
        let worker = self.worker.lock().map_err(|_| STATUS_INTERNAL)?.take();
        if let Some(worker) = worker {
            worker.stop().await?;
        }
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<b::HealthResponse> {
        Ok(Packet::new(b::HealthResponse {
            healthy: self
                .worker
                .lock()
                .map_err(|_| STATUS_INTERNAL)?
                .as_ref()
                .is_some_and(|worker| !worker.is_finished()),
            ..Default::default()
        }))
    }

    async fn cancel_session(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ServiceSession, AttachmentData>,
    ) -> Reply<b::CancelSessionResponse> {
        if request.message.session != "idle" {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        Ok(Packet::new(b::CancelSessionResponse { signalled: false }))
    }

    async fn wait_session_idle(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ServiceSession, AttachmentData>,
    ) -> Reply<wire::Empty> {
        if request.message.session != "idle" {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        Ok(Packet::default())
    }
}

struct Permit<'a>(&'a AtomicBool);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ClearWaiting<'a>(&'a Mutex<WaitSlot>);

impl Drop for ClearWaiting<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            slot.token = None;
        }
    }
}

impl tool::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn effects(
        &self,
        ctx: &CallContext<'_>,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Reply<b::EffectsResponse> {
        self.managed.effects(ctx, request).await
    }

    async fn cancel_batch(
        &self,
        ctx: &CallContext<'_>,
        request: Packet<b::CancelBatchRequest, AttachmentData>,
    ) -> Reply<wire::Empty> {
        self.managed.cancel_batch(ctx, request).await
    }

    async fn cancel_operation(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::CancelOperationRequest, AttachmentData>,
    ) -> Reply<wire::Empty> {
        if request.message.operation_id != "wait" {
            return Err(STATUS_NOT_FOUND.into());
        }
        let mut slot = self.waiting.lock().map_err(|_| STATUS_INTERNAL)?;
        if let Some(token) = slot.token.take() {
            drop(slot);
            token.cancel();
        } else {
            slot.pending_cancel = true;
        }
        Ok(Packet::default())
    }

    async fn submit_batch(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::SubmitBatchRequest, AttachmentData>,
    ) -> Reply<b::SubmitBatchResponse> {
        if request.message.handle == 4 {
            return self.managed.submit_batch(context, request).await;
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        let _permit = Permit(&self.busy);
        let mut reply = Packet::<b::SubmitBatchResponse, _>::default();
        for call in &request.message.calls {
            let session = match call.operation_id.as_str() {
                "wait" => {
                    let token = {
                        let mut slot = self.waiting.lock().map_err(|_| STATUS_INTERNAL)?;
                        if std::mem::take(&mut slot.pending_cancel) {
                            return Err(STATUS_CANCELLED.into());
                        }
                        let token = context.cancellation().child_token();
                        slot.token = Some(token.clone());
                        token
                    };
                    let _clear = ClearWaiting(&self.waiting);
                    token.cancelled().await;
                    return Err(STATUS_CANCELLED.into());
                }
                "reverse-error" => "conformance-error",
                _ => "conformance",
            };
            let exists = context
                .host()
                .call(
                    session_store::SESSION_EXISTS,
                    Packet::new(wire::SessionRef {
                        session: session.into(),
                    }),
                )
                .await?;
            if !exists.message.exists {
                return Err(STATUS_DATA_LOSS.into());
            }
            let input = call
                .call
                .as_ref()
                .and_then(|invocation| invocation.arguments.as_ref())
                .ok_or(STATUS_INVALID_ARGUMENT)?;
            let payload = request.attachment(input)?;
            let output = reply.attach(AttachmentData {
                media: payload.media,
                bytes: payload.bytes.clone(),
            })?;
            reply.message.completions.push(b::ToolCompletion {
                operation_id: call.operation_id.clone(),
                result: Some(wire::ToolResult {
                    outcome: Some(wire::tool_result::Outcome::Output(output)),
                    ..Default::default()
                }),
            });
        }
        Ok(reply)
    }
}

struct Managed;

impl Tool for Managed {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        Ok(b::EffectsResponse {
            footprints: vec![
                b::EffectFootprint {
                    effect_class: b::EffectClass::ReadOnly as i32,
                    ..Default::default()
                };
                request.message.arguments.len()
            ],
        })
    }

    async fn execute(
        &self,
        ctx: &CallContext<'_>,
        _: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        match request.message.operation_id.as_str() {
            "wait" => ctx.cancellation().cancelled().await,
            "panic" => panic!("managed example tool panic"),
            "oversize" => {
                return Ok(ToolOutput {
                    bytes: vec![0; 8192],
                    opaque: true,
                    notices: wire::NoticesPolicy::Unspecified,
                });
            }
            _ => {}
        }
        Ok(ToolOutput {
            bytes: br#"{"managed":true}"#.to_vec(),
            opaque: false,
            notices: wire::NoticesPolicy::Unspecified,
        })
    }
}

hya_bundle_sdk::export_native_bundle_v3!(Example, id = "example/rust-sdk", version = "0.1.0");
