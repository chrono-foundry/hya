//! The test client and endpoint use the published v3 bundle runtime and C ABI.
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::{
    bundle_runtime::{self, AttachmentData, Config, Request, Response},
    dispatch::{
        self,
        bundle::{admission, bundle_api, commit_observer, reducer},
        host::{bundle_storage, event_bus, model_caller, turn_runner},
    },
    ffi::*,
    rpc::{CallError, Encoded, FrameBatch, Method, Packet, WireMessage},
    wire::{self as w, bundle as b, handshake as hs, host as h, stream},
};

const ID: &str = "test/host-peer";
const ADMIT: u64 = 41;
const COMMIT: u64 = 42;
static RECEIPTS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static COMMITTED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// # Safety
///
/// `host` must point to a valid host table for the duration of the call.
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hya_v3_entry(
    host: *const HostTable,
    bundle: *mut BundleTable,
) -> StatusCode {
    let status = unsafe {
        let conduits = PeerConduits {
            ctx: (*host).ctx as usize,
            drain: (*host).conduit_drain_batch.unwrap(),
            close: (*host).conduit_close.unwrap(),
            release: (*host).release_batch_buf.unwrap(),
        };
        bundle_runtime::enter(ID, host, bundle, || {
            let states = Arc::new(Mutex::new(ReducerFixture::default()));
            Config {
                concurrency: hs::Concurrency::Concurrent,
                bootstrap_encoding: ENCODING_PROTOBUF,
                dispatch: Box::new(move |request| {
                    Box::pin(serve(request, states.clone(), conduits))
                }),
            }
        })
    };
    if status == STATUS_OK {
        unsafe { (*bundle).conduit_notify = Some(conduit_notify) };
    }
    status
}

async fn serve(
    mut req: Request<'_>,
    states: Arc<Mutex<ReducerFixture>>,
    conduits: PeerConduits,
) -> Response {
    let encoding = req.context.encoding;
    match (req.interface, req.method) {
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_DESCRIBE) => {
            let requires = dispatch::INTERFACES
                .iter()
                .filter(|(_, id)| (1..=7).contains(id))
                .map(|(name, _)| hs::InterfaceRequirement {
                    interface: (*name).into(),
                    min_revision: 1,
                    ..Default::default()
                })
                .collect();
            let exports = [
                ("Admission", admission::ID, ADMIT),
                ("CommitObserver", commit_observer::ID, COMMIT),
            ]
            .into_iter()
            .map(|(name, id, handle)| hs::Export {
                interface: format!("hya.native.v3.bundle.{name}"),
                interface_id: id,
                revision: 1,
                handle,
                ..Default::default()
            })
            .collect();
            Packet::<_, AttachmentData>::new(hs::DescribeResponse {
                bundle_id: ID.into(),
                bundle_version: "1.0.0".into(),
                encodings: vec![ENCODING_PROTOBUF as i32, ENCODING_PROTOJSON as i32],
                concurrency: hs::Concurrency::Concurrent as i32,
                requires,
                exports,
                registrations: vec![
                    hs::Registration {
                        handle: 44,
                        interface_id: reducer::ID,
                        descriptor: Some(hs::registration::Descriptor::Reducer(
                            b::ReducerRegistration {
                                owner_bundle: ID.into(),
                                schema_version: 1,
                                observed_bundles: vec![],
                            },
                        )),
                    },
                    hs::Registration {
                        interface_id: bundle_api::ID,
                        handle: 43,
                        descriptor: Some(hs::registration::Descriptor::Api(b::ApiRegistration {
                            endpoints: vec![b::Endpoint {
                                id: "offer".into(),
                                path: "/offer".into(),
                                method: w::HttpMethod::Post as i32,
                                scope: b::ApiScope::Session as i32,
                                ..Default::default()
                            }],
                        })),
                    },
                ],
                ..Default::default()
            })
            .encode(encoding)
            .into()
        }
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_NEGOTIATE) => Response::ok(Vec::new()),
        (reducer::ID, method) => {
            states
                .lock()
                .unwrap()
                .dispatch(method, encoding, req.take_packet())
        }
        (702, 8) => {
            let reply = req
                .take_packet()
                .decode::<h::SubscribeResponse>(encoding)
                .unwrap()
                .message;
            conduits.read(reply.conduit.unwrap().id).await
        }
        (702, 9) => {
            let reply = req
                .take_packet()
                .decode::<h::SubscribeResponse>(encoding)
                .unwrap()
                .message;
            let mut closed = ConduitCloseResult {
                undelivered_lossless: 0,
            };
            let status = unsafe {
                (conduits.close)(
                    conduits.ctx as *mut _,
                    reply.conduit.unwrap().id,
                    &mut closed,
                )
            };
            assert_eq!(closed.undelivered_lossless, 0);
            Response::status(status)
        }
        (702, 10) => {
            let stats = states.lock().unwrap();
            let resident = stats
                .active
                .values()
                .map(|state| state.bytes())
                .sum::<usize>();
            Response::ok(
                serde_json::to_vec(&[
                    stats.active.len(),
                    resident,
                    stats.applies,
                    stats.reads,
                    stats.restores,
                    stats.releases,
                ])
                .unwrap(),
            )
        }
        (admission::ID, _) => {
            let request = req
                .take_packet()
                .decode::<b::AdmitRequest>(encoding)
                .unwrap()
                .message;
            assert_eq!(request.handle, ADMIT);
            assert_ne!(req.context.context_token, 0);
            // Reenter the host on the same session. If the outer call did not
            // hold its lease, this would run another turn.
            let err = req
                .call_host_typed(
                    turn_runner::RUN_TURN,
                    Packet::new(h::TurnStartInput {
                        session: request.session,
                        start: h::TurnStart::IfIdle as i32,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, STATUS_ABORTED);
            Packet::<_, AttachmentData>::new(b::AdmitResponse::default())
                .encode(encoding)
                .into()
        }
        (commit_observer::ID, _) => {
            let notice = req
                .take_packet()
                .decode::<b::CommitNotice>(encoding)
                .unwrap()
                .message;
            assert_eq!(notice.receipt_id, COMMIT);
            RECEIPTS.lock().unwrap().push(notice.staging_token);
            COMMITTED.notify_waiters();
            Response::ok(Vec::new())
        }
        (bundle_api::ID, _) => {
            let request = req
                .take_packet()
                .decode::<b::HandleRequest>(encoding)
                .unwrap()
                .message;
            assert_eq!(request.handle, 43);
            let mut packet = Packet::new(w::BundleApiResult {
                status: 200,
                ..Default::default()
            });
            let payload = packet
                .attach(AttachmentData {
                    media: MEDIA_JSON,
                    bytes: br#"{"explicit":true}"#.to_vec(),
                })
                .unwrap();
            // The JSON body deliberately looks like the old convention. Only
            // the typed offer may result in a grant.
            packet.message.body = Some(packet.attach(AttachmentData { media: MEDIA_JSON, bytes: br#"{"events":[{"type":"extension","bundle":"test/host-peer","kind":"fake"}]}"#.to_vec() }).unwrap());
            packet
                .message
                .prepared_event_offers
                .push(w::PreparedEventOffer {
                    session: request.session.unwrap(),
                    kind: "offered".into(),
                    payload: Some(payload),
                });
            packet.encode(encoding).into()
        }
        (701, method) => {
            let packet = req.take_packet();
            req.call_host_encoded(method >> 16, method & 0xffff, packet)
                .await
        }
        (702, 1) => {
            let packet = req.take_packet();
            first_frame::<_, _, stream::TransientState>(
                &req,
                bundle_storage::SUBSCRIBE_TRANSIENT_STATE,
                packet,
            )
            .await
            .into()
        }
        (702, 2) => {
            let packet = req.take_packet();
            first_frame::<_, _, stream::ObserverEvent>(&req, event_bus::SUBSCRIBE, packet)
                .await
                .into()
        }
        (702, 3) => {
            let packet = req.take_packet().decode::<h::ModelCall>(encoding).unwrap();
            let mut updates = Vec::new();
            let unary = req
                .call_host_counted(
                    model_caller::STREAM,
                    packet,
                    NonZeroU64::MIN,
                    |frame: FrameBatch<stream::ModelChunk, AttachmentData>| {
                        assert_eq!(frame.items, NonZeroU64::MIN);
                        updates.push(frame.packet.message.update.unwrap());
                        1
                    },
                )
                .await;
            match unary {
                Ok(result) => {
                    assert!(result.message.conduit.is_none());
                    assert!(updates.iter().any(|update| matches!(update, stream::model_chunk::Update::TextDelta(value) if value == "fixture")));
                    assert!(matches!(
                        updates.last(),
                        Some(stream::model_chunk::Update::Finished(_))
                    ));
                    Response::ok(Vec::new())
                }
                Err(error) => Response::from(Err(error)),
            }
        }
        (702, 4) => {
            let mut packet = req
                .take_packet()
                .decode::<h::StageExtensionEventRequest>(encoding)
                .unwrap();
            packet.message.staging_token = req.context.context_token;
            req.call_host_typed(dispatch::host::session_store::STAGE_EXTENSION_EVENT, packet)
                .await
                .and_then(|reply| reply.encode(encoding))
                .into()
        }
        (702, 5) => {
            loop {
                let notify = COMMITTED.notified();
                if let Some(token) = RECEIPTS.lock().unwrap().pop() {
                    assert_ne!(token, 0);
                    break;
                }
                notify.await;
            }
            Response::ok(Vec::new())
        }
        _ => Response::status(STATUS_UNIMPLEMENTED),
    }
}

async fn first_frame<I: WireMessage, O: WireMessage, F: WireMessage>(
    req: &Request<'_>,
    method: Method<I, O>,
    input: Encoded<AttachmentData>,
) -> Result<Encoded<AttachmentData>, CallError> {
    let encoding = req.context.encoding;
    let input = input.decode(encoding)?;
    let (send, frame) = tokio::sync::oneshot::channel();
    let mut send = Some(send);
    let stream = req.call_host_counted(
        method,
        input,
        NonZeroU64::MIN,
        |item: FrameBatch<F, AttachmentData>| {
            assert_eq!(item.items, NonZeroU64::MIN);
            send.take().unwrap().send(item.packet).ok().unwrap();
            0
        },
    );
    tokio::select! {
        result = stream => Err(result.err().unwrap_or_else(|| STATUS_DATA_LOSS.into())),
        item = frame => item.unwrap().encode(encoding),
    }
}

#[derive(Clone, Copy)]
struct PeerConduits {
    ctx: usize,
    drain: ConduitDrainBatchFn,
    close: ConduitCloseFn,
    release: ReleaseBatchBufFn,
}

static CONDUIT_EDGE: tokio::sync::Notify = tokio::sync::Notify::const_new();

unsafe extern "C" fn conduit_notify(_: *mut std::ffi::c_void, _: u64, _: u32) {
    CONDUIT_EDGE.notify_waiters();
}

impl PeerConduits {
    async fn read(self, id: u64) -> Response {
        loop {
            let notified = CONDUIT_EDGE.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut row = std::mem::MaybeUninit::<ConduitRead>::uninit();
                let mut read = 0;
                let status = unsafe {
                    (self.drain)(self.ctx as *mut _, id, 0, row.as_mut_ptr(), 1, &mut read)
                };
                if status != STATUS_OK {
                    return Response::status(status);
                }
                if read != 0 {
                    let row = unsafe { row.assume_init() };
                    let data =
                        unsafe { std::slice::from_raw_parts(row.payload.ptr, row.payload.len) }
                            .to_vec();
                    unsafe { (self.release)(self.ctx as *mut _, row.header.slab_id) };
                    return Response::ok(data);
                }
            }
            notified.await;
        }
    }
}

#[derive(Clone, Default)]
struct FixtureState {
    count: usize,
    padding: Arc<[u8]>,
}

impl FixtureState {
    fn bytes(&self) -> usize {
        size_of::<Self>() + self.padding.len()
    }
}

#[derive(Default)]
struct ReducerFixture {
    active: BTreeMap<u64, FixtureState>,
    next: u64,
    applies: usize,
    reads: usize,
    restores: usize,
    releases: usize,
}

impl ReducerFixture {
    fn save(&mut self, state: FixtureState, watermark: u64) -> b::StateHandle {
        self.next += 1;
        let handle = b::StateHandle {
            id: self.next,
            retained_bytes: state.bytes() as u64,
            watermark,
        };
        self.active.insert(handle.id, state);
        handle
    }

    fn dispatch(
        &mut self,
        method: u32,
        encoding: u32,
        request: Encoded<AttachmentData>,
    ) -> Response {
        use hya_native_v3_wire::wire::event::Payload;
        match method {
            1 => {
                let packet = request.decode::<b::InitRequest>(encoding).unwrap();
                assert_eq!(packet.message.handle, 44);
                let mut state = FixtureState::default();
                if let Some(snapshot) = &packet.message.snapshot {
                    let view: serde_json::Value =
                        serde_json::from_slice(&packet.attachment(snapshot).unwrap().bytes)
                            .unwrap();
                    state.count = view["count"].as_u64().unwrap() as usize;
                    state.padding = view["padding"].as_str().unwrap().as_bytes().into();
                    self.restores += 1;
                }
                let state = self.save(state, packet.message.watermark);
                Packet::<_, AttachmentData>::new(b::InitResponse { state: Some(state) })
                    .encode(encoding)
                    .into()
            }
            2 => {
                let packet = request.decode::<b::ApplyRequest>(encoding).unwrap();
                let base = packet.message.state_id;
                let mut state = self.active[&base].clone();
                let mut dirty = false;
                let mut overrides = Vec::new();
                assert!(!packet.message.events.is_empty() && packet.message.events.len() <= 32);
                assert!(
                    packet
                        .message
                        .events
                        .windows(2)
                        .all(|pair| pair[0].seq < pair[1].seq)
                );
                for event in &packet.message.events {
                    let Some(Payload::Extension(extension)) =
                        &event.event.as_ref().unwrap().payload
                    else {
                        panic!("expected extension");
                    };
                    match extension.kind.as_str() {
                        "tick" => {
                            dirty = true;
                            state.count += 1;
                            if let Some(payload) = &extension.payload {
                                let value: serde_json::Value = serde_json::from_slice(
                                    &packet.attachment(payload).unwrap().bytes,
                                )
                                .unwrap();
                                if let Some(size) = value.as_u64() {
                                    state.padding = vec![b'x'; size as usize].into();
                                }
                            }
                        }
                        "override" => {
                            let value: serde_json::Value = serde_json::from_slice(
                                &packet
                                    .attachment(extension.payload.as_ref().unwrap())
                                    .unwrap()
                                    .bytes,
                            )
                            .unwrap();
                            overrides.push(b::ToolOutputOverride {
                                part_id: value["part"].as_str().unwrap().into(),
                                output: value["text"].as_str().unwrap().into(),
                            });
                        }
                        _ => {}
                    }
                }
                self.applies += 1;
                let handle = if dirty {
                    self.save(state, packet.message.through_seq)
                } else {
                    b::StateHandle {
                        id: base,
                        retained_bytes: state.bytes() as u64,
                        watermark: packet.message.through_seq,
                    }
                };
                Packet::<_, AttachmentData>::new(b::ApplyResponse {
                    state: Some(handle),
                    dirty,
                    tool_output_overrides: overrides,
                })
                .encode(encoding)
                .into()
            }
            3 => {
                let packet = request.decode::<b::ReducerReadRequest>(encoding).unwrap();
                let state = &self.active[&packet.message.state_id];
                self.reads += 1;
                let mut reply = Packet::new(b::ReducerReadResponse::default());
                reply.message.view = Some(
                    reply
                        .attach(AttachmentData {
                            media: MEDIA_JSON,
                            bytes: serde_json::to_vec(&serde_json::json!({
                                "count": state.count,
                                "padding": std::str::from_utf8(&state.padding).unwrap(),
                            }))
                            .unwrap(),
                        })
                        .unwrap(),
                );
                reply.encode(encoding).into()
            }
            4 => {
                let packet = request.decode::<b::ReleaseRequest>(encoding).unwrap();
                assert!(!packet.message.state_ids.is_empty());
                for id in packet.message.state_ids {
                    assert!(
                        self.active.remove(&id).is_some(),
                        "releasing an unknown generation {id}"
                    );
                }
                self.releases += 1;
                Response::ok(Vec::new())
            }
            _ => Response::status(STATUS_UNIMPLEMENTED),
        }
    }
}
