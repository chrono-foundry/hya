//! The test client and endpoint use the published v3 bundle runtime and C ABI.
#![allow(missing_docs, clippy::unwrap_used)]

use std::num::NonZeroU64;
use std::sync::Mutex;

use hya_native_v3_wire::{
    bundle_runtime::{self, AttachmentData, Config, Request, Response},
    dispatch::{
        self,
        bundle::{admission, bundle_api, commit_observer},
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
    unsafe {
        bundle_runtime::enter(ID, host, bundle, || Config {
            concurrency: hs::Concurrency::Concurrent,
            bootstrap_encoding: ENCODING_PROTOBUF,
            dispatch: Box::new(|request| Box::pin(serve(request))),
        })
    }
}

async fn serve(mut req: Request<'_>) -> Response {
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
                registrations: vec![hs::Registration {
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
                }],
                ..Default::default()
            })
            .encode(encoding)
            .into()
        }
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_NEGOTIATE) => Response::ok(Vec::new()),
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
