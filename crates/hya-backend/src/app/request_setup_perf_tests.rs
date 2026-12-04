//! E4 paired round preparation with an active assistant and an actual
//! workspace-files chat.params hook.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

use hya_core::kernel::request::{
    AttachmentData, RenderedTranscriptCache, projection_to_messages, request_with_messages,
};
use hya_proto::{
    AgentName, Envelope, Event, EventSeq, MessageId, ModelRef, PartId, Projection, Role, SessionId,
    ToolSchema,
};
use hya_provider::router::CompletionRequestView;
use hya_store::TranscriptChange;

struct Counting;

thread_local! {
    static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}

fn count(bytes: usize) {
    let _ = BYTES.try_with(|counter| {
        if let Some(previous) = counter.get() {
            counter.set(Some(previous + bytes));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn fixture(
    bytes: usize,
    session: SessionId,
    model: &ModelRef,
) -> (Projection, Projection, [Envelope; 3]) {
    let agent = AgentName::new("build");
    let mut before = Projection::default();
    let mut push = |event| {
        before.apply(&Envelope {
            seq: EventSeq(before.last_seq + 1),
            ts_millis: 0,
            event,
        });
    };
    let messages = [MessageId::new(), MessageId::new(), MessageId::new()];
    let code: String = "let next = cursor.read_record()?; // preserve error context\n"
        .chars()
        .cycle()
        .take(bytes / 40)
        .collect();
    for (index, message) in messages.into_iter().enumerate() {
        let role = if index == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        push(Event::MessageStarted {
            session,
            message,
            role,
            agent: Some(agent.clone()),
            model: Some(model.clone()),
        });
        if index == 0 {
            let part = PartId::new();
            push(Event::TextStart {
                session,
                message,
                part,
            });
            push(Event::TextDelta {
                session,
                message,
                part,
                delta: "Review this code.".into(),
            });
            continue;
        }
        for _ in 0..20 {
            let part = PartId::new();
            push(Event::TextStart {
                session,
                message,
                part,
            });
            push(Event::TextDelta {
                session,
                message,
                part,
                delta: code.clone(),
            });
        }
    }
    let message = messages[2];
    let part = PartId::new();
    let events = [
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
            delta: ">".repeat(10_000),
        },
    ];
    let mut after = before.clone();
    let tail = events.map(|event| {
        let env = Envelope {
            seq: EventSeq(after.last_seq + 1),
            ts_millis: 0,
            event,
        };
        after.apply(&env);
        env
    });
    (before, after, tail)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "serial release E4; requires HYA_BENCH_WORKSPACE_LIB"]
async fn e4_request_setup() {
    let (chain, workspace_session, _engine, _dir, _loaded) = super::workspace_chat_params().await;
    let model = ModelRef::new("measure/primary");
    let candidate = ModelRef::new("measure/fallback");
    let attachments = AttachmentData::new();
    let tools = vec![ToolSchema {
        name: "read".into(),
        description: "Read a file".into(),
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: None,
    }];
    for (profile, session, agent, hook) in [
        ("bare", SessionId::new(), AgentName::new("kernel"), None),
        (
            "default-workspace-files",
            workspace_session,
            AgentName::new("build"),
            Some(&chain),
        ),
    ] {
        for bytes in [640_000, 1_310_000, 2_410_000] {
            let (mut before, mut after, tail) = fixture(bytes, session, &model);
            let changes: Vec<_> = tail
                .iter()
                .filter_map(|env| TranscriptChange::from_event(&env.event))
                .collect();
            let Event::TextStart { message, part, .. } = tail[1].event else {
                unreachable!("fixture always adds a text part");
            };
            let undo = [TranscriptChange::PartDeleted(message, part)];
            for incremental in [false, true] {
                let mut times = Vec::with_capacity(21);
                let mut allocations = Vec::with_capacity(21);
                let mut cache = RenderedTranscriptCache::default();
                cache.update(&agent, &before, &model, &attachments, None);
                let mut prompt_tools = tools.clone();
                for _ in 0..22 {
                    let start = Instant::now();
                    BYTES.set(Some(0));
                    let messages = if incremental {
                        cache.update(&agent, &after, &model, &attachments, Some(&changes));
                        cache.take_messages()
                    } else {
                        projection_to_messages(&agent, &after, &model, &attachments)
                    };
                    let mut round = request_with_messages(
                        "system",
                        if incremental {
                            std::mem::take(&mut prompt_tools)
                        } else {
                            prompt_tools.clone()
                        },
                        &model,
                        messages,
                        None,
                    );
                    if let Some(hook) = hook {
                        hook.chat_params(super::hook_context(session), &mut round)
                            .await;
                    }
                    let attempt = if incremental {
                        let view = CompletionRequestView::new(&mut round, &candidate, None);
                        black_box((view.model(), view.request()));
                        None
                    } else {
                        black_box(round.tools.clone());
                        let mut attempt = round.clone();
                        attempt.model.clone_from(&candidate);
                        Some(attempt)
                    };
                    allocations.push(BYTES.replace(None).unwrap());
                    times.push(start.elapsed().as_nanos());
                    drop(black_box(attempt));
                    if hook.is_some() {
                        assert!(
                            round
                                .system
                                .as_deref()
                                .unwrap()
                                .contains("<available_references>")
                        );
                    }
                    if incremental {
                        prompt_tools = round.tools;
                        cache.reclaim_messages(round.messages);
                        // Restore the projection outside the timed region so each
                        // measured step starts from the same-sized warm history.
                        before.last_seq = after.last_seq + 1;
                        after.last_seq = before.last_seq + 3;
                        cache.update(&agent, &before, &model, &attachments, Some(&undo));
                    }
                }
                // Leave out the first sample, allowing the native hook to warm its cache.
                times.remove(0);
                allocations.remove(0);
                times.sort_unstable();
                allocations.sort_unstable();
                println!(
                    "E4 profile={profile} context_bytes={bytes} delta_bytes=10000 incremental={incremental} n=21 median_ns={} min_ns={} max_ns={} alloc_bytes={} alloc_min={} alloc_max={}",
                    times[10],
                    times[0],
                    times[20],
                    allocations[10],
                    allocations[0],
                    allocations[20]
                );
            }
        }
    }
}
