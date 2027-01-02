//! A published slot belongs to one native generation. Do not look it up by
//! bundle name after activation, even if another generation has taken over.
use super::generation::NativeGeneration;
use crate::hya_bus::{
    self as bus, CallContext, Endpoint, Error, MountHandler, Offer, Reply, Spec, StreamEndpoint,
    StreamHandler, StreamPeer, StreamRequest,
};
use crate::load::bus_bridge::{self, NativeSide};
use crate::load::native_generation::bus::{read_spec, write_spec};
use crate::load::native_rpc::{Peer, offered_events};
use crate::load::native_v3::stream::{accept_budget, conduit, conduit_ref, lifetime};
use crate::mount_table::ExecutionMode;
use crate::tool_loader::{
    BusLayer, Call, CallOptions, HOST_MESSAGE_BYTES, LoadedV3, Payload, V3Client,
};
use futures::future::BoxFuture;
use hya_domain::domain::bus_mount::{MountPoint, SystemMountKind};
use hya_native_v3_wire::{
    dispatch::bundle::capability_provider,
    ffi::*,
    rpc::{CallError, Packet, bus as transport},
    wire::{
        ConduitRef,
        bundle::{AcceptBusStreamRequest, ExecuteCapabilityRequest},
    },
};
use std::sync::{Arc, Weak};
use tokio_util::task::task_tracker::TaskTrackerToken;

const _: () = assert!(bus::MAX_PAYLOAD == BUS_MAX_PAYLOAD);

/// A tool runs through its own export, never through the bus.
fn is_tool(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Tool,
            ..
        })
    )
}

struct Provider {
    generation: Weak<NativeGeneration>,
    handle: u64,
    mode: ExecutionMode,
    pin: Option<TaskTrackerToken>,
}

/// Callable endpoints of one generation.
#[derive(Default)]
pub struct Offers {
    pub contracts: Vec<Offer>,
    pub mounts: Vec<MountHandler>,
    /// Every mount whose export implements `OpenStream`, whether or not the
    /// mount advertises streams.
    pub streams: Vec<StreamHandler>,
}

pub fn offers(generation: &Arc<NativeGeneration>) -> Result<Offers, Error> {
    let desc = &generation.loaded.description;
    // A project-only copy or a server-only service in a CLI host cannot START.
    if generation.services.is_empty()
        && desc
            .exports
            .iter()
            .any(|e| e.interface == "hya.native.v3.bundle.Service")
    {
        return Ok(Offers::default());
    }
    let endpoint = |handle, mode| {
        Arc::new(Provider {
            generation: Arc::downgrade(generation),
            handle,
            mode,
            pin: None,
        })
    };
    let mut out = Offers::default();
    // The SDK lists a contract mount in both tables. Its mount row wins,
    // because only that one carries the execution mode.
    for row in &desc.mount_offers {
        let mode = ExecutionMode::from_proto_u32(row.mode).unwrap_or(ExecutionMode::Scoped);
        let endpoint = endpoint(row.handle, mode);
        let spec = row.spec.clone().map(read_spec).transpose()?;
        if let Some(spec) = spec.clone() {
            out.contracts.push(Offer {
                spec,
                endpoint: endpoint.clone(),
            });
        }
        let Some(export) = desc
            .exports
            .iter()
            .find(|e| e.interface_id == capability_provider::ID && e.handle == row.handle)
        else {
            continue;
        };
        if is_tool(&row.point) {
            continue;
        }
        if export.revision >= capability_provider::OPEN_STREAM.id.since {
            out.streams.push(StreamHandler {
                point: row.point.clone(),
                spec,
                endpoint: endpoint.clone(),
            });
        }
        if matches!(MountPoint::parse(&row.point), Ok(MountPoint::System { .. })) {
            out.mounts.push(MountHandler {
                point: row.point.clone(),
                endpoint,
            });
        }
    }
    for row in &desc.capability_offers {
        let spec = read_spec(row.spec.clone().ok_or(Error::Invalid)?)?;
        if out.contracts.iter().all(|o| o.spec != spec) {
            out.contracts.push(Offer {
                spec,
                endpoint: endpoint(row.handle, ExecutionMode::Pure),
            });
        }
    }
    Ok(out)
}

impl Provider {
    fn pin(&self) -> Result<Arc<Self>, Error> {
        if self.mode != ExecutionMode::Pure {
            return Err(Error::Incompatible);
        }
        let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
        Ok(Arc::new(Self {
            generation: self.generation.clone(),
            handle: self.handle,
            mode: self.mode,
            pin: Some(generation.loaded.bus.pin()?),
        }))
    }

    async fn load(
        &self,
        generation: &NativeGeneration,
        ctx: &CallContext,
    ) -> Result<Arc<LoadedV3>, Error> {
        let lazy = &generation.loaded;
        // Hot providers without a service have no START barrier. Avoid
        // registering two waiters for a load that has already completed.
        // Admission still checks retirement, revocation and cancellation.
        if generation.services.is_empty()
            && let Some(raw) = lazy.get_if_loaded()
        {
            return Ok(Arc::clone(raw));
        }
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Err(Error::Cancelled),
            () = lazy.bus.retiring(), if self.pin.is_none() => Err(Error::Unavailable),
            result = async {
                lazy.wait_services_ready().await;
                if !generation.services.is_empty() && !lazy.bus.ready() {
                    return Err(Error::Unavailable)
                }
                if self.pin.is_some() {
                    if lazy.bus.stale() { return Err(Error::Unavailable); }
                    lazy.get_or_load_async().await.map_err(|_| Error::Unavailable)
                } else {
                    lazy.load_for_bus().await
                }
            } => result,
        }
    }

    fn start(
        &self,
        client: &V3Client,
        ctx: CallContext,
        spec: Option<&Spec>,
        opts: CallOptions,
        packet: Payload,
    ) -> Result<Call, Error> {
        match self.mode {
            ExecutionMode::Pure => client.invoke_for_session(ctx.session, opts, packet, None),
            ExecutionMode::Scoped => client.invoke_scoped_capability(
                ctx.session,
                opts,
                packet,
                None,
                ctx.mount_point.map(|point| BusLayer {
                    point,
                    cursor: ctx.stack_cursor as u32,
                    exact: spec.cloned().map(write_spec),
                }),
                ctx.call_chain,
            ),
        }
        .map_err(|_| Error::Unavailable)
    }
}

/// Recheck cancellation and the deadline once the call is admitted.
fn check_live(ctx: &CallContext) -> Result<(), Error> {
    lifetime(ctx).check().map_err(|e| {
        if e.code == STATUS_CANCELLED {
            Error::Cancelled
        } else {
            Error::Deadline
        }
    })
}

fn failure(err: &CallError) -> Error {
    match err.code {
        STATUS_CANCELLED => Error::Cancelled,
        STATUS_DEADLINE_EXCEEDED => Error::Deadline,
        STATUS_RESOURCE_EXHAUSTED => Error::Limit,
        STATUS_INVALID_ARGUMENT => Error::Invalid,
        STATUS_PERMISSION_DENIED => Error::Denied,
        STATUS_UNAVAILABLE => Error::Unavailable,
        // Such as the outcome of its own `invoke_next`.
        code @ STATUS_UNKNOWN..=STATUS_UNAUTHENTICATED if code != STATUS_DATA_LOSS => {
            Error::Provider(code)
        }
        _ => Error::BadReply,
    }
}

/// Whether a reply names the requested contract, or none if none was.
fn echoes(exact: Option<hya_native_v3_wire::wire::CapabilitySpec>, spec: Option<&Spec>) -> bool {
    matches!(exact.map(read_spec).transpose(), Ok(reply) if reply.as_ref() == spec)
}

// A dropped host waiter must not release admission while a native callback
// still runs. Only cancellation needs a separate drain task.
struct EngineCall<'a> {
    client: &'a V3Client,
    pending: Option<(Call, TaskTrackerToken)>,
}

impl Drop for EngineCall<'_> {
    fn drop(&mut self) {
        if let Some((call, admission)) = self.pending.take() {
            self.client.cancel(call.id());
            tokio::spawn(async move {
                let _admission = admission;
                call.wait().await;
            });
        }
    }
}

// A validated spec has at most two 64-byte names and one 32-byte digest.
// Both protobuf and protojson fit the control frame even at the inline
// binary limit. Larger bodies require a negotiated opaque attachment.
const _: () = assert!(BINARY_MAX_PAYLOAD.div_ceil(3) * 4 + 4096 <= HOST_MESSAGE_BYTES);

impl Endpoint for Provider {
    fn execute_if_fits<'a>(
        &'a self,
        ctx: CallContext,
        spec: &'a Spec,
        body: bus::UnaryPayload<'a>,
    ) -> BoxFuture<'a, Result<Option<Reply>, Error>> {
        Box::pin(async move {
            if body.input_bytes.max(body.reply_bytes) > BINARY_MAX_PAYLOAD
                && !self
                    .generation
                    .upgrade()
                    .ok_or(Error::Unavailable)?
                    .loaded
                    .description
                    .bus_attachments
            {
                return Ok(None);
            }
            self.execute(ctx, Some(spec), (body.encode)())
                .await
                .map(Some)
        })
    }

    fn bind_pure(self: Arc<Self>) -> Result<Arc<dyn Endpoint>, Error> {
        Ok(self.pin()?)
    }

    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        Box::pin(async move {
            let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
            let lazy = &generation.loaded;
            let loaded = self.load(&generation, &ctx).await?;
            let method = capability_provider::EXECUTE;
            let encoding = loaded.encoding as u32;
            // A legacy handler would see an empty request and could execute it.
            if payload.len() > BINARY_MAX_PAYLOAD && !loaded.description.bus_attachments {
                return Err(Error::Incompatible);
            }
            let packet = transport::pack(ExecuteCapabilityRequest {
                handle: self.handle,
                exact: spec.cloned().map(write_spec),
                payload,
                mount_point: ctx.mount_point.clone(),
                stack_cursor: ctx.stack_cursor as u32,
            })
            .map_err(|_| Error::Limit)?
            .encode(encoding)
            .map_err(|_| Error::Invalid)?;
            if packet.message.len() > HOST_MESSAGE_BYTES {
                return Err(Error::Limit);
            }
            let opts = options(method.id, encoding, &ctx);
            let client = loaded.client();
            let in_flight = match &self.pin {
                Some(pin) => lazy.bus.admit_pinned(pin)?,
                None => lazy.bus.admit()?,
            };
            check_live(&ctx)?;
            let cancel = ctx.cancel.clone();
            let call = self.start(&client, ctx, spec, opts, packet)?;
            let reply = if self.pin.is_some() {
                let mut running = EngineCall {
                    client: &client,
                    pending: Some((call, in_flight)),
                };
                let Some((call, _)) = &mut running.pending else {
                    unreachable!()
                };
                let reply = call.wait_ref().await;
                running.pending = None;
                reply
            } else {
                Peer::wait_with(&client, call, Some(&cancel)).await
            };
            let response = Peer::decode_reply_raw(encoding, method, reply)
                .and_then(transport::unpack_packet)
                .map_err(|err| failure(&err))?;
            if !echoes(response.message.exact.clone(), spec) {
                return Err(Error::BadReply);
            }
            if response.message.payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            let offers = &response.message.prepared_event_offers;
            if self.mode == ExecutionMode::Pure && !offers.is_empty() {
                return Err(Error::PureEvents);
            }
            let events = offered_events(&response, offers, &lazy.description.bundle_id)
                .map_err(|_| Error::BadReply)?;
            Ok(Reply {
                payload: response.message.payload,
                events,
            })
        })
    }
}

fn options(
    method: hya_native_v3_wire::rpc::MethodId,
    encoding: u32,
    ctx: &CallContext,
) -> CallOptions {
    CallOptions {
        interface_id: method.interface,
        method_id: method.method,
        encoding,
        deadline_mono_ns: ctx.deadline_mono_ns,
        ..Default::default()
    }
}

impl StreamEndpoint for Provider {
    fn bind_pure_stream(self: Arc<Self>) -> Result<Arc<dyn StreamEndpoint>, Error> {
        Ok(self.pin()?)
    }

    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        Box::pin(async move {
            let accept = async {
                let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
                let loaded = self.load(&generation, &ctx).await?;
                self.accept(&generation, &loaded, &ctx, spec, request).await
            };
            // A pinned engine decision may take as long as it needs.
            if self.pin.is_some() {
                return accept.await;
            }
            tokio::time::timeout(accept_budget(&ctx)?, accept)
                .await
                .unwrap_or(Err(Error::Deadline))
        })
    }
}

impl Provider {
    async fn accept(
        &self,
        generation: &NativeGeneration,
        loaded: &LoadedV3,
        ctx: &CallContext,
        spec: Option<&Spec>,
        request: StreamRequest,
    ) -> Result<StreamPeer, Error> {
        let lazy = &generation.loaded;
        let method = capability_provider::OPEN_STREAM;
        let encoding = loaded.encoding as u32;
        let client = loaded.client();
        let in_flight = match &self.pin {
            Some(pin) => lazy.bus.admit_pinned(pin)?,
            None => lazy.bus.admit()?,
        };
        check_live(ctx)?;
        let open = |direction| {
            client
                .open_bus_conduit(conduit(&request.limits, direction))
                .map_err(|_| Error::Unavailable)
        };
        let (recv, to_bundle) = open(HOST_TO_BUNDLE)?;
        let (send, from_bundle) = open(BUNDLE_TO_HOST)?;
        let describe = |id| {
            Some(ConduitRef {
                id,
                ..conduit_ref(&request.limits)
            })
        };
        let packet = Packet::new(AcceptBusStreamRequest {
            handle: self.handle,
            exact: spec.cloned().map(write_spec),
            mount_point: ctx.mount_point.clone(),
            stack_cursor: ctx.stack_cursor as u32,
            recv_conduit: describe(recv),
            send_conduit: describe(send),
            stream_id: request.stream_id,
            metadata: request.metadata,
        })
        .encode(encoding)
        .map_err(|_| Error::Invalid)?;
        if packet.message.len() > HOST_MESSAGE_BYTES {
            return Err(Error::Limit);
        }
        let opts = options(method.id, encoding, ctx);
        let call = self.start(&client, ctx.clone(), spec, opts, packet)?;
        // A provider may ignore cancellation. Its generation then waits for the
        // reply, but the caller and the conduits do not.
        let cancel = ctx.cancel.child_token();
        let _abandoned = cancel.clone().drop_guard();
        let reply = tokio::spawn(async move {
            let _in_flight = in_flight;
            Peer::wait_with(&client, call, Some(&cancel)).await
        });
        let reply = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
            () = lazy.bus.retiring(), if self.pin.is_none() => return Err(Error::Unavailable),
            reply = reply => reply.map_err(|_| Error::Unavailable)?,
        };
        let response = Peer::decode_reply_raw(encoding, method, reply)
            .map_err(|err| match err.code {
                STATUS_UNIMPLEMENTED => Error::Unsupported,
                STATUS_FAILED_PRECONDITION => Error::Refused,
                _ => failure(&err),
            })?
            .message;
        if !response.accepted {
            return Err(Error::Refused);
        }
        if !echoes(response.exact, spec) {
            return Err(Error::BadReply);
        }
        Ok(Box::new(bus_bridge::Provider::Native {
            side: NativeSide {
                to_bundle,
                from_bundle,
            },
            retired: if self.pin.is_some() {
                ctx.cancel.clone()
            } else {
                lazy.bus.retirement()
            },
        }))
    }
}
