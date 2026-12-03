//! E4 measures time and allocations for the per-step request passes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use hya_core::kernel::request::{
    AttachmentData, projection_to_messages, request_sha256, request_with_messages,
};
use hya_proto::context::REASONING_CONTENT_TYPE;
use hya_proto::context_tokens::TokenAccounting;
use hya_proto::{
    AgentName, Envelope, Event, EventSeq, FinishReason, ModelRef, Projection, Role, SessionId,
    ToolName,
};
use hya_provider::{OpenAiChatProtocol, Protocol, ReasoningReplayPolicy};
use serde_json::json;

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Median ns, min ns, max ns, allocations and bytes allocated of one run of `f`.
fn measure<T>(reps: usize, mut f: impl FnMut() -> T) -> (u64, u64, u64, u64, u64) {
    let mut times = Vec::with_capacity(reps);
    let (mut allocs, mut bytes) = (0, 0);
    for _ in 0..reps {
        let (a0, b0) = (
            ALLOCS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed),
        );
        let t = Instant::now();
        let out = f();
        times.push(t.elapsed().as_nanos() as u64);
        allocs = ALLOCS.load(Ordering::Relaxed) - a0;
        bytes = BYTES.load(Ordering::Relaxed) - b0;
        drop(std::hint::black_box(out));
    }
    times.sort_unstable();
    (times[reps / 2], times[0], times[reps - 1], allocs, bytes)
}

fn synthetic_context(kb: usize, agent: &AgentName, model: &ModelRef) -> Vec<Event> {
    let session: SessionId = "hysec_00000000000000000000".parse().unwrap();
    let mut events = Vec::new();
    for turn in 0..kb / 32 {
        let id = |offset| format!("00000000-0000-4000-8000-{:012x}", turn * 8 + offset);
        let user = id(0).parse().unwrap();
        let message = id(1).parse().unwrap();
        let prompt = id(2).parse().unwrap();
        let thought = id(3).parse().unwrap();
        let part = id(4).parse().unwrap();
        let reply = id(6).parse().unwrap();
        let call = id(5).parse().unwrap();
        let name = ToolName::new("read");
        let path = format!("src/module_{turn}.rs");
        let source: String = (0..280)
            .map(|line| format!(
                "{line:03}  pub fn load_{turn}_{line}(path: &Path) -> Result<Record> {{ read_record(path).context(\"load record\") }}\n"
            ))
            .collect();
        let reasoning = format!("Inspect {path} before suggesting a change. ")
            + &"Check how the loader handles I/O errors and whether callers retain the original path. ".repeat(30);
        events.extend([
            Event::MessageStarted {
                session,
                message: user,
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message: user,
                part: prompt,
            },
            Event::TextDelta {
                session,
                message: user,
                part: prompt,
                delta: format!("Review the error handling in {path} and summarize it."),
            },
            Event::MessageFinished {
                session,
                message: user,
                role: Role::User,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
            Event::MessageStarted {
                session,
                message,
                role: Role::Assistant,
                agent: Some(agent.clone()),
                model: Some(model.clone()),
            },
            Event::StepStarted {
                session,
                message,
                step: 0,
                view: None,
            },
            Event::ReasoningStart {
                session,
                message,
                part: thought,
                reason: None,
            },
            Event::ReasoningDelta {
                session,
                message,
                part: thought,
                delta: reasoning,
            },
            Event::ReasoningEnd {
                session,
                message,
                part: thought,
                provider_data: Some(json!({ "type": REASONING_CONTENT_TYPE })),
            },
            Event::ToolCallRequested {
                session,
                message,
                part,
                call,
                name,
                input: json!({ "path": path }),
                provider_data: None,
            },
            Event::StepFinished {
                session,
                message,
                step: 0,
                finish: FinishReason::ToolCalls,
                error: None,
            },
            Event::ToolResult {
                session,
                message,
                part,
                call,
                output: json!({ "content": source }),
                time_ms: 1,
                authorization: None,
            },
            Event::StepStarted {
                session,
                message,
                step: 1,
                view: None,
            },
            Event::TextStart {
                session,
                message,
                part: reply,
            },
            Event::TextDelta {
                session,
                message,
                part: reply,
                delta: format!("The functions in {path} attach a load-record label to I/O errors."),
            },
            Event::StepFinished {
                session,
                message,
                step: 1,
                finish: FinishReason::Stop,
                error: None,
            },
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ]);
    }
    events
}

#[test]
#[ignore = "perf-verify harness"]
fn perf_request_passes() {
    let dir = std::env::var_os("PERF_CTX").map(std::path::PathBuf::from);
    let reps: usize = std::env::var("PERF_REPS").map_or(21, |v| v.parse().unwrap());
    let agent = AgentName::new("hya-bare");
    let model = ModelRef::new("deepseek/deepseek-chat");
    let attachments = AttachmentData::new();
    for kb in [512, 1024, 2048] {
        let events = if let Some(dir) = &dir {
            let text = std::fs::read_to_string(dir.join(format!("ctx_{kb}.jsonl"))).unwrap();
            text.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        } else {
            synthetic_context(kb, &agent, &model)
        };
        let envelopes: Vec<Envelope> = events
            .into_iter()
            .enumerate()
            .map(|(i, event)| Envelope {
                seq: EventSeq(i as u64 + 1),
                ts_millis: 0,
                event,
            })
            .collect();
        let projection = Projection::from_events(&envelopes);
        let messages = projection_to_messages(&agent, &projection, &model, &attachments);
        let request = request_with_messages("system prompt", Vec::new(), &model, messages, None);
        let body = OpenAiChatProtocol.encode(&request).unwrap();
        let body_bytes = serde_json::to_vec(&body).unwrap().len();
        if dir.is_none() {
            let messages = body["messages"].as_array().unwrap();
            assert!(messages.iter().any(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("Review the error handling"))
            }));
            assert!(messages.iter().any(|m| {
                m["reasoning_content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                    && m["tool_calls"].is_array()
            }));
            assert!(messages.iter().any(|m| m["role"] == "tool"));
            let target = kb * 1024;
            assert!(
                (target * 9 / 10..=target * 11 / 10).contains(&body_bytes),
                "expected about {target} request bytes, got {body_bytes}"
            );
        }
        let accounting = TokenAccounting::default();
        let rows = [
            (
                "1_rebuild",
                measure(reps, || {
                    projection_to_messages(&agent, &projection, &model, &attachments)
                }),
            ),
            ("2_clone", measure(reps, || request.clone())),
            (
                "3a_encode_value",
                measure(reps, || OpenAiChatProtocol.encode(&request).unwrap()),
            ),
            (
                "3b_encode_bytes",
                measure(reps, || serde_json::to_vec(&body).unwrap()),
            ),
            (
                "4_token_estimate",
                measure(reps, || {
                    accounting.estimate_request(
                        &request.messages,
                        request.system.as_deref(),
                        &request.tools,
                        ReasoningReplayPolicy::ReasoningContent,
                    )
                }),
            ),
            (
                "5_sha256",
                measure(reps, || request_sha256(&request).unwrap()),
            ),
        ];
        let mut total = (0, 0, 0);
        for (name, (med, min, max, allocs, bytes)) in rows {
            total = (total.0 + med, total.1 + allocs, total.2 + bytes);
            println!(
                "E4 ctx_kb={kb} body_bytes={body_bytes} messages={} pass={name} median_us={:.0} min_us={:.0} max_us={:.0} n={reps} allocs={allocs} alloc_bytes={bytes}",
                request.messages.len(),
                med as f64 / 1e3,
                min as f64 / 1e3,
                max as f64 / 1e3,
            );
        }
        println!(
            "E4 ctx_kb={kb} body_bytes={body_bytes} pass=sum median_us={:.0} allocs={} alloc_bytes={}",
            total.0 as f64 / 1e3,
            total.1,
            total.2
        );
    }
}
