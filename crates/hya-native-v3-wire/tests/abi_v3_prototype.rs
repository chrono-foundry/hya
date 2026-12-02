//! In-process prototype and opt-in native ABI boundary benchmarks.
#![allow(missing_docs, clippy::unwrap_used)]

#[path = "prototype/operations.rs"]
mod operations;
#[path = "prototype/transport.rs"]
mod transport;
#[path = "prototype/workloads.rs"]
mod workloads;

use hya_native_v3_wire::{ffi::*, wire};
use operations::*;
use transport::*;

fn control<T: prost::Message + Default + serde::de::DeserializeOwned>(
    endpoint: &Endpoint,
    encoding: Encoding,
    route: (u32, u32),
    request: &(impl prost::Message + serde::Serialize),
    attachments: &[Attachment],
) -> T {
    control_with(
        endpoint,
        encoding,
        route,
        request,
        attachments,
        |response, _| response,
    )
}

fn control_with<T, R>(
    endpoint: &Endpoint,
    encoding: Encoding,
    route: (u32, u32),
    request: &(impl prost::Message + serde::Serialize),
    attachments: &[Attachment],
    accept: impl FnOnce(T, &[Attachment]) -> R,
) -> R
where
    T: prost::Message + Default + serde::de::DeserializeOwned,
{
    let request = encoding.encode(request);
    let response = endpoint.invoke(
        matches!(route, UNARY | EFFECTS),
        encoding,
        route,
        &request,
        attachments,
        |status, body, atts| {
            if status != STATUS_OK {
                return Err(status);
            }
            encoding.decode::<T>(body).map(|value| accept(value, atts))
        },
    );
    response.unwrap_or_else(|status| panic!("route {route:?} returned status {status}"))
}

#[test]
fn ffi_dispatch_completes_once_in_both_encodings() {
    for encoding in [Encoding::Protobuf, Encoding::Protojson] {
        let endpoint = endpoint();
        let reply: wire::bundle::InitResponse = control(
            &endpoint,
            encoding,
            INIT,
            &wire::bundle::InitRequest::default(),
            &[],
        );
        assert_eq!(reply.state.unwrap().id, 1);
        let rejected = endpoint.invoke(
            false,
            encoding,
            (u32::MAX, 0),
            &[],
            &[],
            |status, bytes, atts| (status, bytes.is_empty(), atts.is_empty()),
        );
        assert_eq!(rejected, (STATUS_UNIMPLEMENTED, true, true));
        let malformed = endpoint.invoke(false, encoding, INIT, b"\xff", &[], |code, _, _| code);
        assert_eq!(malformed, STATUS_INVALID_ARGUMENT);
        assert_eq!(
            endpoint.counts.get(),
            Counts {
                calls: 3,
                callbacks: 3,
                request_bytes: 1 + encoding.encode(&wire::bundle::InitRequest::default()).len()
                    as u64,
                response_bytes: endpoint.counts.get().response_bytes,
                ..Counts::default()
            }
        );
    }
}

#[test]
fn attachment_uses_one_copy_or_transfers_the_same_slab() {
    for encoding in [Encoding::Protobuf, Encoding::Protojson] {
        let raw = br#"{"text":"payload"}"#;
        let endpoint = endpoint();
        let transferred = endpoint.slab(raw.len(), MEDIA_JSON, |bytes| bytes.copy_from_slice(raw));
        let slab_ptr = transferred.bytes.ptr;
        let request = wire::ToolInvocation {
            arguments: Some(wire::AttachmentRef { index: 0 }),
            ..Default::default()
        };
        for (index, att) in [transferred, borrowed(raw, MEDIA_JSON)]
            .into_iter()
            .enumerate()
        {
            control_with(
                &endpoint,
                encoding,
                UNARY,
                &request,
                &[att],
                |response: wire::ToolResult, atts| {
                    assert!(matches!(
                        response.outcome,
                        Some(wire::tool_result::Outcome::Output(wire::AttachmentRef {
                            index: 0
                        }))
                    ));
                    assert_eq!(atts.len(), 1);
                    assert_eq!(atts[0].kind, ATTACHMENT_SLAB);
                    endpoint.read_slab(atts[0], |result| {
                        assert_eq!(result, raw);
                        if index == 0 {
                            assert_eq!(atts[0].slab_id, transferred.slab_id);
                            assert_eq!(atts[0].bytes.ptr, slab_ptr);
                            assert_eq!(atts[0].bytes.len, transferred.bytes.len);
                        }
                    });
                    endpoint.release_slab(atts[0]);
                },
            );
            assert_eq!(endpoint.counts.get().copies, index as u64);
        }
    }
}

#[test]
fn conduit_round_trip_credit_and_slab_ownership() {
    let endpoint = endpoint();
    let size = size_of::<ConduitRecord>() as u64;
    let grant = endpoint.open(
        Encoding::Protobuf,
        2 * (size + size_of::<Attachment>() as u64 + 4),
        "test",
    );
    let slab = endpoint.slab(4, MEDIA_TEXT, |buf| buf.copy_from_slice(b"slab"));
    let slab_ptr = slab.bytes.ptr;
    let mut source = *b"wire";
    let local = [slab];
    let (status, result) = endpoint.push(
        grant.id,
        &[
            record(1, borrowed(&source, MEDIA_TEXT), &local),
            record(2, borrowed(b"next", MEDIA_TEXT), &[]),
            record(3, borrowed(b"last", MEDIA_TEXT), &[]),
        ],
    );
    assert_eq!(
        (status, result.accepted, result.credit_bytes),
        (STATUS_RESOURCE_EXHAUSTED, 2, 0)
    );
    source.fill(0);
    let _ = std::hint::black_box(source);
    assert_eq!(endpoint.counts.get().readable, 1);
    unsafe {
        endpoint.drain(grant.id, size - 1, |records| assert!(records.is_empty()));
    }
    unsafe {
        endpoint.drain(grant.id, grant.conduit_cap, |records| {
            assert_eq!(
                records.iter().map(|record| record.seq).collect::<Vec<_>>(),
                [1, 2]
            );
            assert_eq!(slice(records[0].payload.bytes.ptr, 4), b"wire");
            let [received] = slice(records[0].attachments.ptr, records[0].attachments.len) else {
                panic!("missing slab")
            };
            assert_eq!(received.bytes.ptr, slab_ptr);
            assert_eq!(received.bytes.len, 4);
            endpoint.read_slab(*received, |data| {
                assert_eq!(data, b"slab");
            });
            endpoint.release_slab(*received);
        });
    }
    assert_eq!(endpoint.counts.get().copies, 2);
    assert_eq!(endpoint.counts.get().writable, 1);
    let oversized = vec![0; grant.max_record_bytes as usize];
    let (status, result) = endpoint.push(
        grant.id,
        &[
            record(3, borrowed(b"x", MEDIA_TEXT), &[]),
            record(4, borrowed(&oversized, MEDIA_TEXT), &[]),
        ],
    );
    assert_eq!((status, result.accepted), (STATUS_INVALID_ARGUMENT, 0));
    let (status, result) =
        endpoint.push(grant.id, &[record(3, borrowed(b"last", MEDIA_TEXT), &[])]);
    assert_eq!((status, result.accepted), (STATUS_OK, 1));
    assert_eq!(endpoint.counts.get().readable, 2);
    assert_eq!(endpoint.close(grant.id).undelivered_lossless, 1);
}
