use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    time::Instant,
};

use hya_native_v3_wire::wire::{bundle, host, provider, stream};
use hya_runtime_abi::{
    ExtensionEventContext, ProjectionReducer, hya_proto as v2,
    hya_provider::{CompletionRequest, Protocol},
    hya_tool,
};

use super::{MEDIA_JSON, control, control_with, operations::*, transport::*, wire};

const ENCODINGS: [Encoding; 2] = [Encoding::Protobuf, Encoding::Protojson];
const BATCH: usize = 64;
const TOOLS: usize = 2_560;
const EVENTS: usize = 2_300;
const READS_PER_STREAM: usize = 100;
const PREFIX: usize = 1_200_000;

struct CountingAllocator;

thread_local! {
    static ALLOCS: Cell<Option<u64>> = const { Cell::new(None) };
}

fn allocation() {
    let _ = ALLOCS.try_with(|count| {
        if let Some(n) = count.get() {
            count.set(Some(n + 1));
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        allocation();
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Debug, Clone, Copy)]
struct Sample {
    wall_ns: u64,
    cpu_ns: u64,
    allocations: u64,
    counts: Counts,
}

fn cpu_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) },
        0
    );
    let time = unsafe { time.assume_init() };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

fn measure<R>(run: impl FnOnce() -> R) -> (R, Sample) {
    let started_cpu = cpu_ns();
    let start = Instant::now();
    ALLOCS.set(Some(0));
    let result = black_box(run());
    let allocations = ALLOCS.replace(None).unwrap();
    let wall_ns = start.elapsed().as_nanos() as u64;
    let cpu_ns = cpu_ns() - started_cpu;
    (
        result,
        Sample {
            wall_ns,
            cpu_ns,
            allocations,
            counts: Counts::default(),
        },
    )
}

#[derive(Clone, Copy, Debug)]
enum Path {
    Direct,
    Wire(Encoding),
}

impl Path {
    fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct-v2",
            Self::Wire(Encoding::Protobuf) => "protobuf",
            Self::Wire(Encoding::Protojson) => "protojson",
        }
    }
}

fn json_fixture(size: usize) -> Vec<u8> {
    let raw = format!(
        r#"{{"text":"{}"}}"#,
        "x".repeat(size - br#"{"text":""}"#.len())
    );
    assert_eq!(raw.len(), size);
    raw.into_bytes()
}

fn segment(kind: provider::SegmentKind, revision: u64, text: String) -> provider::EncodeSegment {
    provider::EncodeSegment {
        kind: kind as i32,
        revision,
        content: Some(provider::encode_segment::Content::Messages(
            provider::MessageSegment {
                messages: vec![wire::Message {
                    message_id: MESSAGE.into(),
                    role: wire::MessageRole::User as i32,
                    parts: vec![wire::MessagePart {
                        part_id: PART.into(),
                        content: Some(wire::message_part::Content::Text(text)),
                    }],
                    ..Default::default()
                }],
            },
        )),
    }
}

fn invoke_model<R>(
    endpoint: &Endpoint,
    encoding: Encoding,
    request: &provider::EncodeRequest,
    read: impl FnOnce(&[u8]) -> R,
) -> (u64, R) {
    control_with(
        endpoint,
        encoding,
        MODEL,
        request,
        &[],
        |response: provider::EncodeResponse, atts| {
            let reference = response.request.unwrap().json_body.unwrap();
            let att = atts[reference.index as usize];
            assert_eq!(att.kind, super::ATTACHMENT_SLAB);
            let output = endpoint.read_slab(att, read);
            endpoint.release_slab(att);
            (response.encoder, output)
        },
    )
}

#[test]
fn segment_invalidation_preserves_prefix_and_removes_the_suffix() {
    use provider::SegmentKind::{History, Tail};
    for encoding in ENCODINGS {
        let endpoint = endpoint();
        let (encoder, ()) = invoke_model(
            &endpoint,
            encoding,
            &provider::EncodeRequest {
                segments: vec![
                    segment(History, 3, "stale-2".into()),
                    segment(History, 1, "prefix".into()),
                    segment(History, 2, "stale-1".into()),
                    segment(Tail, 1, "old tail".into()),
                ],
                ..Default::default()
            },
            |body| {
                assert_eq!(
                    body,
                    br#"{"messages":["prefix","stale-1","stale-2","old tail"]}"#
                )
            },
        );

        let (updated, ()) = invoke_model(
            &endpoint,
            encoding,
            &provider::EncodeRequest {
                encoder: Some(encoder),
                invalidate: vec![provider::SegmentInvalidation {
                    kind: History as i32,
                    from_revision: 2,
                }],
                segments: vec![
                    segment(History, 2, "replacement\"".into()),
                    segment(Tail, 2, "new tail".into()),
                ],
                ..Default::default()
            },
            |body| {
                assert_eq!(
                    body,
                    br#"{"messages":["prefix","replacement\"","new tail"]}"#
                )
            },
        );
        assert_eq!(encoder, updated);

        invoke_model(
            &endpoint,
            encoding,
            &provider::EncodeRequest {
                encoder: Some(encoder),
                ..Default::default()
            },
            |body| {
                assert_eq!(
                    body,
                    br#"{"messages":["prefix","replacement\"","new tail"]}"#
                )
            },
        );
    }
}

fn model_case(path: Path, delta: Option<usize>) -> Sample {
    use provider::SegmentKind::{History, Tail};
    let prefix = "p".repeat(PREFIX - 1000);
    let replacement = "r".repeat(1000);
    let tail = "t".repeat(delta.unwrap_or_default());
    let texts = if delta.is_some() {
        vec![prefix.as_str(), &replacement, &tail]
    } else {
        vec![prefix.as_str(), &replacement]
    };
    let expected = serde_json::to_vec(&serde_json::json!({ "messages": texts })).unwrap();
    match path {
        Path::Direct => {
            let request = CompletionRequest {
                model: v2::ModelRef::new("fixture"),
                system: None,
                tools: Vec::new(),
                temperature: None,
                max_output_tokens: None,
                reasoning: None,
                headers: Default::default(),
                messages: texts
                    .into_iter()
                    .map(|text| v2::Message::User {
                        id: MESSAGE.parse().unwrap(),
                        parts: vec![v2::Part::Text {
                            id: PART.parse().unwrap(),
                            text: text.into(),
                        }],
                    })
                    .collect(),
            };
            let protocol = black_box(&DirectProtocol as &dyn Protocol);
            let (output, mut sample) =
                measure(|| serde_json::to_vec(&protocol.encode(&request).unwrap()).unwrap());
            assert_eq!(output, expected);
            // Protocol::encode clones the full set of input text into its value tree.
            sample.counts = Counts {
                copies: 1,
                calls: 1,
                ..Counts::default()
            };
            sample
        }
        Path::Wire(encoding) => {
            let endpoint = endpoint();
            let request = if delta.is_some() {
                let (encoder, ()) = invoke_model(
                    &endpoint,
                    encoding,
                    &provider::EncodeRequest {
                        segments: vec![
                            segment(History, 1, prefix),
                            segment(History, 2, "s".repeat(1000)),
                        ],
                        ..Default::default()
                    },
                    |_| (),
                );
                provider::EncodeRequest {
                    encoder: Some(encoder),
                    invalidate: vec![provider::SegmentInvalidation {
                        kind: History as i32,
                        from_revision: 2,
                    }],
                    segments: vec![segment(History, 2, replacement), segment(Tail, 3, tail)],
                    ..Default::default()
                }
            } else {
                provider::EncodeRequest {
                    segments: vec![
                        segment(History, 1, prefix),
                        segment(History, 2, replacement),
                    ],
                    ..Default::default()
                }
            };
            // Validate the entire response after the measured callback, while its slab is owned by the caller.
            endpoint.counts.set(Counts::default());
            let ((result, att), mut sample) = measure(|| {
                control_with(
                    &endpoint,
                    encoding,
                    MODEL,
                    &request,
                    &[],
                    |response: provider::EncodeResponse, atts| {
                        let index = response
                            .request
                            .as_ref()
                            .unwrap()
                            .json_body
                            .as_ref()
                            .unwrap()
                            .index as usize;
                        (response, atts[index])
                    },
                )
            });
            assert_eq!(result.encoder, 1);
            endpoint.read_slab(att, |body| assert_eq!(body, expected));
            endpoint.release_slab(att);
            sample.counts = endpoint.counts.get();
            sample
        }
    }
}

fn unary_case(path: Path) -> Sample {
    let raw = json_fixture(500_000);
    match path {
        Path::Direct => {
            let ctx = tool_context();
            let tool = black_box(&DirectTool as &dyn hya_tool::Tool);
            let (body, mut sample) = measure(|| direct_tool(tool, &ctx, &raw));
            assert_eq!(body, raw);
            sample.counts.calls = 1;
            sample
        }
        Path::Wire(encoding) => {
            let endpoint = endpoint();
            let request = tool_invocation(0);
            let (output, mut sample) = measure(|| {
                control_with(
                    &endpoint,
                    encoding,
                    UNARY,
                    &request,
                    &[borrowed(&raw, MEDIA_JSON)],
                    |result: wire::ToolResult, atts| output_from(result, atts),
                )
            });
            endpoint.read_slab(output, |body| assert_eq!(body, raw));
            endpoint.release_slab(output);
            sample.counts = endpoint.counts.get();
            assert!(sample.counts.copies <= 1);
            sample
        }
    }
}

fn tool_context() -> hya_tool::ToolCtx {
    hya_tool::ToolCtx::new(
        ".".into(),
        hya_tool::PermissionPlane::new(Default::default()).0,
        Default::default(),
    )
}

fn tool_invocation(index: usize) -> wire::ToolInvocation {
    wire::ToolInvocation {
        call_id: index.to_string(),
        tool: "bench".into(),
        arguments: Some(wire::AttachmentRef {
            index: index as u32,
        }),
    }
}

fn output_from(result: wire::ToolResult, atts: &[super::Attachment]) -> super::Attachment {
    let Some(wire::tool_result::Outcome::Output(reference)) = result.outcome else {
        panic!("missing tool output")
    };
    let output = atts[reference.index as usize];
    assert_eq!(output.kind, super::ATTACHMENT_SLAB);
    output
}

fn tools_case(path: Path) -> Sample {
    let inputs: Vec<_> = (0..TOOLS)
        .map(|index| {
            let mut raw = json_fixture(4_096);
            let index = format!("{index:04}");
            let end = raw.len() - 2;
            raw[end - index.len()..end].copy_from_slice(index.as_bytes());
            raw
        })
        .collect();
    match path {
        Path::Direct => {
            let ctx = tool_context();
            let tool = black_box(&DirectTool as &dyn hya_tool::Tool);
            let (count, mut sample) = measure(|| {
                inputs
                    .iter()
                    .enumerate()
                    .filter(|&(index, raw)| {
                        assert_eq!(
                            black_box(permission(black_box(index as u64 + 1))),
                            wire::PermissionDecision::AllowOnce
                        );
                        direct_tool(tool, &ctx, raw) == *raw
                    })
                    .count()
            });
            assert_eq!(count, TOOLS);
            sample.counts.calls = 2 * TOOLS as u64;
            sample
        }
        Path::Wire(encoding) => {
            let endpoint = endpoint();
            let grant = endpoint.open(encoding, 64 * 1024, "hya.native.v3.bundle.ToolCompletion");
            endpoint.state.borrow_mut().completion_conduit = grant.id;
            let batches: Vec<_> = (0..TOOLS)
                .step_by(BATCH)
                .map(|start| {
                    let effects = (start..start + BATCH)
                        .map(|index| host::ToolEffect {
                            effect_id: index as u64 + 1,
                            effect: Some(host::tool_effect::Effect::Permission(
                                host::CheckPermission::default(),
                            )),
                        })
                        .collect();
                    let calls = (0..BATCH)
                        .map(|offset| bundle::ToolBatchItem {
                            operation_id: (start + offset).to_string(),
                            context_token: 1,
                            staging_token: 1,
                            call: Some(tool_invocation(offset)),
                            ..Default::default()
                        })
                        .collect();
                    let input: Vec<_> = inputs[start..start + BATCH]
                        .iter()
                        .map(|raw| borrowed(raw, MEDIA_JSON))
                        .collect();
                    (
                        host::ApplyEffectsRequest { effects },
                        bundle::SubmitBatchRequest {
                            handle: 1,
                            calls,
                            completion_conduit: 0,
                        },
                        input,
                    )
                })
                .collect();
            let (count, mut sample) = measure(|| {
                let mut count = 0;
                for (batch, (effects, request, input)) in batches.iter().enumerate() {
                    let replies: host::ApplyEffectsResponse =
                        control(&endpoint, encoding, EFFECTS, effects, &[]);
                    assert_eq!(replies.completions.len(), BATCH);
                    for (effect, completion) in effects.effects.iter().zip(replies.completions) {
                        assert_eq!(effect.effect_id, completion.effect_id);
                        assert!(
                            matches!(completion.outcome, Some(host::effect_completion::Outcome::Permission(decision))
                            if decision.decision == wire::PermissionDecision::AllowOnce as i32)
                        );
                    }
                    let reply: bundle::SubmitBatchResponse =
                        control(&endpoint, encoding, SUBMIT, request, input);
                    assert!(reply.completions.is_empty());
                    // Drain views are consumed before the next conduit operation.
                    unsafe {
                        endpoint.drain(grant.id, grant.conduit_cap, |records| {
                            for (index, record) in records.iter().enumerate() {
                                let body =
                                    slice(record.payload.bytes.ptr, record.payload.bytes.len);
                                let completion: bundle::ToolCompletion =
                                    encoding.decode(body).unwrap();
                                assert_eq!(
                                    completion.operation_id,
                                    request.calls[index].operation_id
                                );
                                let local = slice(record.attachments.ptr, record.attachments.len);
                                let output = output_from(completion.result.unwrap(), local);
                                endpoint.read_slab(output, |body| {
                                    assert_eq!(body, inputs[batch * BATCH + index])
                                });
                                endpoint.release_slab(output);
                                count += 1;
                            }
                        });
                    }
                }
                count
            });
            assert_eq!(count, TOOLS);
            assert_eq!(endpoint.close(grant.id).undelivered_lossless, 0);
            sample.counts = endpoint.counts.get();
            assert_eq!(
                sample.counts,
                Counts {
                    copies: 2 * TOOLS as u64,
                    calls: (2 * TOOLS / BATCH) as u64,
                    callbacks: (2 * TOOLS / BATCH) as u64,
                    pushes: (TOOLS / BATCH) as u64,
                    drains: (TOOLS / BATCH) as u64,
                    readable: (TOOLS / BATCH) as u64,
                    writable: 0,
                    ..sample.counts
                }
            );
            sample
        }
    }
}

fn reducer_read(endpoint: &Endpoint, encoding: Encoding, id: u64) -> u64 {
    control_with(
        endpoint,
        encoding,
        READ,
        &bundle::ReducerReadRequest {
            handle: 1,
            state_id: id,
            field_mask: None,
        },
        &[],
        |response: bundle::ReducerReadResponse, atts| {
            let att = atts[response.view.unwrap().index as usize];
            let sum = endpoint.read_slab(att, |body| serde_json::from_slice(body).unwrap());
            endpoint.release_slab(att);
            sum
        },
    )
}

fn reducer_release(endpoint: &Endpoint, encoding: Encoding, id: u64) {
    let _: wire::Empty = control(
        endpoint,
        encoding,
        RELEASE,
        &bundle::ReleaseRequest {
            handle: 1,
            state_id: 0,
            state_ids: vec![id],
        },
        &[],
    );
}

fn reducer_case(path: Path) -> Sample {
    let expected = (1..=EVENTS as u64).sum::<u64>();
    match path {
        Path::Direct => {
            let reducer = black_box(&DirectReducer as &dyn ProjectionReducer);
            let events: Vec<_> = (1..=EVENTS as u64)
                .map(|seq| ExtensionEventContext {
                    session: SESSION.parse().unwrap(),
                    seq: v2::EventSeq(seq),
                    ts_millis: 0,
                    bundle: "bench".into(),
                    kind: "increment".into(),
                    payload: seq.into(),
                })
                .collect();
            let mut state = reducer.initial_state();
            let ((), mut sample) = measure(|| {
                for event in &events {
                    reducer.apply(&mut state, event).unwrap();
                }
            });
            assert_eq!(state.as_u64(), Some(expected));
            sample.counts.calls = EVENTS as u64;
            sample
        }
        Path::Wire(encoding) => {
            let endpoint = endpoint();
            let init: bundle::InitResponse = control(
                &endpoint,
                encoding,
                INIT,
                &bundle::InitRequest {
                    handle: 1,
                    session: SESSION.into(),
                    watermark: 0,
                    snapshot: None,
                },
                &[],
            );
            let initial = init.state.unwrap().id;
            let raw: Vec<_> = (1..=EVENTS).map(|n| n.to_string()).collect();
            let batches: Vec<_> = raw
                .chunks(BATCH)
                .enumerate()
                .map(|(batch, raw)| {
                    let events: Vec<_> = raw
                        .iter()
                        .enumerate()
                        .map(|(index, _)| wire::Envelope {
                            session: SESSION.into(),
                            seq: (batch * BATCH + index + 1) as u64,
                            timestamp_millis: 0,
                            event: Some(wire::Event {
                                payload: Some(wire::event::Payload::Extension(
                                    wire::EventExtension {
                                        bundle: "bench".into(),
                                        kind: "increment".into(),
                                        payload: Some(wire::AttachmentRef {
                                            index: index as u32,
                                        }),
                                    },
                                )),
                            }),
                        })
                        .collect();
                    let atts: Vec<_> = raw
                        .iter()
                        .map(|text| borrowed(text.as_bytes(), MEDIA_JSON))
                        .collect();
                    (
                        bundle::ApplyRequest {
                            handle: 1,
                            state_id: 0,
                            through_seq: events.last().unwrap().seq,
                            events,
                        },
                        atts,
                    )
                })
                .collect();
            endpoint.counts.set(Counts::default());
            let (latest, mut sample) = measure(|| {
                let mut state = initial;
                for (mut request, attachments) in batches {
                    request.state_id = state;
                    let reply: bundle::ApplyResponse =
                        control(&endpoint, encoding, APPLY, &request, &attachments);
                    let next = reply.state.unwrap();
                    assert_eq!(next.watermark, request.through_seq);
                    if state != initial {
                        reducer_release(&endpoint, encoding, state);
                    }
                    state = next.id;
                }
                state
            });
            sample.counts = endpoint.counts.get();
            assert_eq!(reducer_read(&endpoint, encoding, initial), 0);
            assert_eq!(reducer_read(&endpoint, encoding, latest), expected);
            reducer_release(&endpoint, encoding, latest);
            reducer_release(&endpoint, encoding, initial);
            assert_eq!(sample.counts.calls, (2 * EVENTS.div_ceil(BATCH) - 1) as u64);
            assert_eq!(sample.counts.callbacks, sample.counts.calls);
            assert_eq!(sample.counts.readable + sample.counts.writable, 0);
            sample
        }
    }
}

// A synthetic second of complete SSE reads at a 10 ms cadence. Replay without
// sleeps or transport so charged time is CPU-side framing and boundary work.
fn stream_case(path: Path, streams: usize, tokens_per_second: usize) -> Sample {
    let per_read = tokens_per_second / READS_PER_STREAM;
    let tokens = streams * tokens_per_second;
    let fixture = (0..per_read)
        .map(|index| format!("data: {{\"text\":\"t{index:02}\"}}\n\n"))
        .collect::<String>();
    let sessions: Vec<_> = (0..streams)
        .map(|index| format!("hysec_{index:020}"))
        .collect();
    let expected = (tokens, tokens * 3);
    let frames = || {
        fixture
            .strip_suffix("\n\n")
            .unwrap()
            .split("\n\n")
            .map(|frame| frame.strip_prefix("data: ").unwrap())
    };

    match path {
        Path::Direct => {
            let protocol = black_box(&DirectProtocol as &dyn Protocol);
            let mut decoders: Vec<_> = sessions
                .iter()
                .map(|session| {
                    protocol.decoder(session.parse().unwrap(), MESSAGE.parse().unwrap(), None)
                })
                .collect();
            let (result, mut sample) = measure(|| {
                let (mut count, mut bytes) = (0, 0);
                for tick in 0..READS_PER_STREAM {
                    for decoder in &mut decoders {
                        for frame in frames() {
                            for event in decoder.push(frame).unwrap() {
                                let v2::Event::TextDelta { delta, .. } = event else {
                                    unreachable!()
                                };
                                count += 1;
                                bytes += delta.len();
                            }
                        }
                        if tick + 1 == READS_PER_STREAM {
                            assert!(decoder.finish().unwrap().is_empty());
                        }
                    }
                }
                (count, bytes)
            });
            assert_eq!(result, expected);
            sample.counts.calls = (tokens + streams) as u64;
            sample
        }
        Path::Wire(encoding) => {
            let endpoint = endpoint();
            let grant = endpoint.open(encoding, 64 * 1024, "hya.native.v3.stream.ObserverEvent");
            let decoders: Vec<_> = sessions
                .iter()
                .map(|session| {
                    let opened: provider::OpenDecoderResponse = control(
                        &endpoint,
                        encoding,
                        OPEN_DECODER,
                        &provider::OpenDecoderRequest {
                            handle: 1,
                            session: session.clone(),
                            message_id: MESSAGE.into(),
                            reasoning_effort: None,
                        },
                        &[],
                    );
                    opened.decoder
                })
                .collect();
            endpoint.counts.set(Counts::default());
            let (result, mut sample) = measure(|| {
                let (mut count, mut bytes) = (0, 0);
                let mut attachments = Vec::with_capacity(per_read);
                let mut request = provider::DecodeReadRequest {
                    decoder: 0,
                    frames: Vec::with_capacity(per_read),
                    eof: false,
                    durable_conduit: grant.id,
                    live_conduit: None,
                    ..Default::default()
                };
                for tick in 0..READS_PER_STREAM {
                    request.eof = tick + 1 == READS_PER_STREAM;
                    for &decoder in &decoders {
                        request.decoder = decoder;
                        request.frames.clear();
                        attachments.clear();
                        for (index, frame) in frames().enumerate() {
                            attachments.push(borrowed(frame.as_bytes(), MEDIA_JSON));
                            request.frames.push(provider::SseFrame {
                                data: Some(wire::AttachmentRef {
                                    index: index as u32,
                                }),
                                ..Default::default()
                            });
                        }
                        let reply: provider::DecodeReadResponse =
                            control(&endpoint, encoding, DECODE_READ, &request, &attachments);
                        assert_eq!(reply.records_emitted as usize, per_read);
                        // Drain views are consumed before the next conduit operation.
                        unsafe {
                            endpoint.drain(grant.id, grant.conduit_cap, |records| {
                                for (index, record) in records.iter().enumerate() {
                                    assert_eq!(record.seq as usize, tick * per_read + index + 1);
                                    let body =
                                        slice(record.payload.bytes.ptr, record.payload.bytes.len);
                                    let event: stream::ObserverEvent =
                                        encoding.decode(body).unwrap();
                                    let envelope = event.envelope.unwrap();
                                    let Some(wire::event::Payload::TextDelta(delta)) =
                                        envelope.event.unwrap().payload
                                    else {
                                        unreachable!()
                                    };
                                    count += 1;
                                    bytes += delta.delta.len();
                                }
                            });
                        }
                    }
                }
                (count, bytes)
            });
            sample.counts = endpoint.counts.get();
            assert_eq!(result, expected);
            let reads = (streams * READS_PER_STREAM) as u64;
            assert_eq!(
                sample.counts,
                Counts {
                    copies: tokens as u64,
                    calls: reads,
                    callbacks: reads,
                    pushes: reads,
                    drains: reads,
                    readable: reads,
                    writable: 0,
                    ..sample.counts
                }
            );
            for decoder in decoders {
                let _: wire::Empty = control(
                    &endpoint,
                    encoding,
                    RELEASE_DECODER,
                    &provider::ReleaseDecoderRequest { decoder },
                    &[],
                );
            }
            assert_eq!(endpoint.close(grant.id).undelivered_lossless, 0);
            sample
        }
    }
}

#[derive(Clone, Copy)]
enum Case {
    Model(Option<usize>),
    Unary,
    Tools,
    Reducer,
    Stream(usize, usize),
}

const CASES: [(&str, Case); 9] = [
    ("1a", Case::Model(None)),
    ("1b", Case::Model(Some(10_000))),
    ("1b-1k", Case::Model(Some(1_000))),
    ("2", Case::Unary),
    ("3", Case::Tools),
    ("4", Case::Reducer),
    ("5a", Case::Stream(1, 5_000)),
    ("5b", Case::Stream(100, 5_000)),
    ("5c", Case::Stream(1_000, 100)),
];

impl Case {
    fn run(self, path: Path) -> Sample {
        match self {
            Self::Model(delta) => model_case(path, delta),
            Self::Unary => unary_case(path),
            Self::Tools => tools_case(path),
            Self::Reducer => reducer_case(path),
            Self::Stream(streams, rate) => stream_case(path, streams, rate),
        }
    }

    fn units(self) -> u64 {
        match self {
            Self::Tools => TOOLS as u64,
            Self::Reducer => EVENTS as u64,
            Self::Stream(streams, rate) => (streams * rate) as u64,
            _ => 1,
        }
    }
}

fn summary(samples: &[Sample], metric: impl Fn(&Sample) -> u64) -> (f64, u64, u64, u64) {
    let mut values: Vec<_> = samples.iter().map(metric).collect();
    values.sort_unstable();
    let n = values.len();
    let median = (values[(n - 1) / 2] as f64 + values[n / 2] as f64) / 2.0;
    (
        median,
        values[(n * 95).div_ceil(100) - 1],
        values[0],
        values[n - 1],
    )
}

#[test]
#[ignore = "release-only timing campaign; use --ignored --nocapture --test-threads=1"]
fn abi_v3_prototype_bench() {
    let n: usize = std::env::var("HYA_ABI_V3_SAMPLES").map_or(5, |s| s.parse().unwrap());
    assert!(
        n == 1 || n >= 5,
        "use one smoke sample or at least five timing samples"
    );
    if cfg!(debug_assertions) {
        panic!("build the benchmark with --release");
    }
    let paths = [
        Path::Direct,
        Path::Wire(Encoding::Protobuf),
        Path::Wire(Encoding::Protojson),
    ];

    for (label, case) in CASES {
        let mut samples: [Vec<Sample>; 3] = std::array::from_fn(|_| Vec::with_capacity(n));
        for repetition in 0..n {
            // Rotate the first path to avoid consistently favoring one encoding.
            for offset in 0..paths.len() {
                let index = (repetition + offset) % paths.len();
                let path = paths[index];
                let sample = case.run(path);
                println!(
                    "sample case={label} path={} rep={} units={} {sample:?}",
                    path.label(),
                    repetition + 1,
                    case.units()
                );
                samples[index].push(sample);
            }
        }
        let direct_cpu = summary(&samples[0], |sample| sample.cpu_ns).0;
        let direct_wall = summary(&samples[0], |sample| sample.wall_ns).0;
        for (path, samples) in paths.into_iter().zip(samples) {
            let first = samples[0];
            assert!(
                samples
                    .iter()
                    .all(|s| s.allocations == first.allocations && s.counts == first.counts),
                "allocation or boundary counters varied for {label} {}",
                path.label()
            );
            let wall = summary(&samples, |sample| sample.wall_ns);
            let cpu = summary(&samples, |sample| sample.cpu_ns);
            let units = case.units() as f64;
            println!(
                "summary case={label} path={} n={n} wall_ns(median,p95,min,max)={wall:?} cpu_ns(median,p95,min,max)={cpu:?} wall_ns_per_unit={:.2} extra_wall_ns_per_unit={:.2} cpu_ns_per_unit={:.2} extra_cpu_ns_per_unit={:.2} allocs={} {:?}",
                path.label(),
                wall.0 / units,
                (wall.0 - direct_wall) / units,
                cpu.0 / units,
                (cpu.0 - direct_cpu) / units,
                first.allocations,
                first.counts,
            );
        }
    }
}
