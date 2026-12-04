//! E4 measures time and allocations for the per-step request passes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use hya_backend::core::kernel::request::{
    AttachmentData, projection_to_messages, request_sha256, request_with_messages,
};
use hya_native_v3_wire::domain::context::REASONING_CONTENT_TYPE;
use hya_native_v3_wire::domain::context_tokens::TokenAccounting;
use hya_native_v3_wire::domain::{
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

#[test]
#[ignore = "release E4 warm request passes"]
fn perf_request_incremental_passes() {
    use hya_backend::core::kernel::request::RenderedTranscriptCache;
    use hya_native_v3_wire::domain::bench::phase;
    use hya_native_v3_wire::domain::{MessageId, PartId};
    use hya_provider::{HttpProvider, http::RequestBodyCache, router::CompletionRequestView};
    use hya_store::TranscriptChange;
    use hya_tool::rewrite::ModelWindow;

    let reps: usize = std::env::var("PERF_REPS").map_or(21, |v| v.parse().unwrap());
    assert!(reps > 0);
    let agent = AgentName::new("hya-bare");
    let model = ModelRef::new("deepseek/deepseek-chat");
    let attachments = AttachmentData::new();
    let session: SessionId = "hysec_00000000000000000000".parse().unwrap();
    let window = ModelWindow {
        max_context: 1_000_000,
        usage_reporting: false,
        reasoning_replay: ReasoningReplayPolicy::ReasoningContent,
        sends_tool_images: false,
    };

    let route = HttpProvider::new_openai_chat(
        "deepseek",
        "http://localhost",
        None,
        ["deepseek-chat".into()],
    )
    .unwrap();
    for (kb, context_bytes) in [(512, 640_000), (1024, 1_310_000), (2048, 2_410_000)] {
        let events = synthetic_context(kb, &agent, &model);
        let base_bytes: usize = events
            .iter()
            .map(|event| match event {
                Event::TextDelta { delta, .. } | Event::ReasoningDelta { delta, .. } => delta.len(),
                Event::ToolResult { output, .. } => output["content"].as_str().unwrap().len(),
                _ => 0,
            })
            .sum();
        let mut before = Projection::default();
        let mut push = |event| apply_request_event(&mut before, event);
        for event in events {
            push(event);
        }
        let user = MessageId::new();
        let prompt = PartId::new();
        push(Event::MessageStarted {
            session,
            message: user,
            role: Role::User,
            agent: None,
            model: None,
        });
        push(Event::TextStart {
            session,
            message: user,
            part: prompt,
        });
        let active_text = "ready";
        push(Event::TextDelta {
            session,
            message: user,
            part: prompt,
            delta: "a".repeat(context_bytes - base_bytes - active_text.len()),
        });
        let message = MessageId::new();
        push(Event::MessageStarted {
            session,
            message,
            role: Role::Assistant,
            agent: Some(agent.clone()),
            model: Some(model.clone()),
        });
        push(Event::StepStarted {
            session,
            message,
            step: 0,
            view: None,
        });
        let ready = PartId::new();
        push(Event::TextStart {
            session,
            message,
            part: ready,
        });
        push(Event::TextDelta {
            session,
            message,
            part: ready,
            delta: active_text.into(),
        });
        let part = PartId::new();
        let tail = [
            Event::StepStarted {
                session,
                message,
                step: 1,
                view: None,
            },
            Event::TextStart {
                session,
                message,
                part,
            },
            Event::TextDelta {
                session,
                message,
                part,
                delta: "x".repeat(10_000),
            },
        ];
        let changes: Vec<_> = tail
            .iter()
            .filter_map(TranscriptChange::from_event)
            .collect();
        let mut after = before.clone();
        for event in tail {
            apply_request_event(&mut after, event);
        }
        let mut cache = RenderedTranscriptCache::default();
        cache.update(&agent, &before, &model, &attachments, None);
        let mut seed =
            request_with_messages("system", Vec::new(), &model, cache.take_messages(), None);
        let mut wire = RequestBodyCache::default();
        wire.begin_request(0, Some(0));
        route
            .encoded_body_bytes(
                CompletionRequestView::new(&mut seed, &model, None).with_body_cache(&mut wire),
            )
            .unwrap();
        cache
            .request_sha256(&seed, Some(0), seed.messages.len())
            .unwrap();
        cache.reclaim_messages(seed.messages);

        let expected = request_with_messages(
            "system",
            Vec::new(),
            &model,
            projection_to_messages(&agent, &after, &model, &attachments),
            None,
        );
        let golden_hash = request_sha256(&expected).unwrap();
        let golden_body =
            serde_json::to_vec(&route.encoded_body(expected.clone()).unwrap()).unwrap();
        let golden_count = TokenAccounting::default().estimate_request(
            &expected.messages,
            expected.system.as_deref(),
            &expected.tools,
            window.reasoning_replay,
        );
        let overhead = TokenAccounting::default().estimate_request(
            &[],
            expected.system.as_deref(),
            &expected.tools,
            window.reasoning_replay,
        );
        let mut rows: [Vec<f64>; 6] = std::array::from_fn(|_| Vec::with_capacity(reps));
        let mut wire_bytes = 0;
        phase::set_enabled(true);
        for i in 0..=reps {
            let token_before = phase::snapshot()[phase::TOKEN_ESTIMATE].1;
            let start = Instant::now();
            cache.update(&agent, &after, &model, &attachments, Some(&changes));
            let rendered = Instant::now();
            let mut request =
                request_with_messages("system", Vec::new(), &model, cache.take_messages(), None);
            let cut = request.messages.len();
            let digest = cache.request_sha256(&request, Some(0), cut).unwrap();
            let hashed = Instant::now();
            wire.begin_request(cache.unchanged_prefix(), Some(0));
            let attempt =
                CompletionRequestView::new(&mut request, &model, None).with_body_cache(&mut wire);
            std::hint::black_box((attempt.model(), attempt.request()));
            let candidate = Instant::now();
            let tokens = cache
                .request_tokens(attempt.request(), Some(cut), Some(overhead))
                .estimate(attempt.request(), window);
            let counted = Instant::now();
            let bytes = route.encoded_body_bytes(attempt).unwrap();
            let encoded = Instant::now();
            let token_elapsed = std::time::Duration::from_nanos(
                phase::snapshot()[phase::TOKEN_ESTIMATE].1 - token_before,
            );
            let render_and_count = (rendered - start) + (counted - candidate);
            wire_bytes = bytes.len();

            assert_eq!(tokens, golden_count);
            assert_eq!(digest, golden_hash);
            assert_eq!(&bytes[..], golden_body, "E4 iteration {i}");
            std::hint::black_box(&bytes);
            if i > 0 {
                for (row, elapsed) in rows.iter_mut().zip([
                    render_and_count.saturating_sub(token_elapsed),
                    candidate - hashed,
                    encoded - counted,
                    token_elapsed,
                    hashed - rendered,
                    encoded - start,
                ]) {
                    row.push(elapsed.as_secs_f64() * 1e6);
                }
            }
            cache.reclaim_messages(request.messages);
            before.last_seq = after.last_seq + 1;
            after.last_seq = before.last_seq + 3;
            cache.update(
                &agent,
                &before,
                &model,
                &attachments,
                Some(&[TranscriptChange::PartDeleted(message, part)]),
            );
            wire.invalidate_from(cache.unchanged_prefix());
        }
        phase::set_enabled(false);
        for (pass, row) in [
            "render",
            "candidate",
            "encode_and_serialize",
            "token_estimate",
            "sha256",
            "sum",
        ]
        .into_iter()
        .zip(&mut rows)
        {
            row.sort_by(f64::total_cmp);
            println!(
                "E4 context_bytes={context_bytes} delta_bytes=10000 wire_bytes={wire_bytes} pass={pass} n={reps} median_us={:.1} min_us={:.1} max_us={:.1}",
                row[reps / 2],
                row[0],
                row[reps - 1],
            );
        }
    }
}

fn apply_request_event(projection: &mut Projection, event: Event) {
    projection.apply(&Envelope {
        seq: EventSeq(projection.last_seq + 1),
        ts_millis: 0,
        event,
    });
}
