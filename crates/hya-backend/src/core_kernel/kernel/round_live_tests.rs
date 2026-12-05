#![allow(clippy::unwrap_used)]

use super::*;
use futures::future::BoxFuture;
use futures::stream;
use hya_native_v3_wire::domain::ToolName;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Trace(Mutex<Vec<(Instant, bool, Event)>>, AtomicUsize);

impl Emit for Trace {
    fn emit<'a>(
        &'a self,
        _: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.lock().unwrap().extend(
                events
                    .into_iter()
                    .map(|event| (Instant::now(), true, event)),
            );
            Ok(())
        })
    }

    fn emit_before_tools<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.emit(session, events).await })
    }

    fn live(&self, event: Event) {
        self.0.lock().unwrap().push((Instant::now(), false, event));
    }
}

#[derive(Clone, Copy)]
struct TextPart {
    session: SessionId,
    message: MessageId,
    part: PartId,
}

impl TextPart {
    fn new() -> Self {
        Self {
            session: SessionId::new(),
            message: MessageId::new(),
            part: PartId::new(),
        }
    }

    fn start(self) -> Event {
        let Self {
            session,
            message,
            part,
        } = self;
        Event::TextStart {
            session,
            message,
            part,
        }
    }

    fn delta(self, delta: &str) -> Event {
        let Self {
            session,
            message,
            part,
        } = self;
        Event::TextDelta {
            session,
            message,
            part,
            delta: delta.into(),
        }
    }

    fn end(self) -> Event {
        Event::TextEnd {
            session: self.session,
            message: self.message,
            part: self.part,
        }
    }

    async fn drain(
        self,
        trace: &Trace,
        complete: Option<&dyn CompleteText>,
        events: EventStream,
        cancel: &CancellationToken,
    ) -> (Result<(), CoreError>, Option<FinishReason>) {
        let mut drained = CompleteBuilder::default();
        let result = drain(
            trace,
            complete,
            self.session,
            self.message,
            events.map(|item| item.map(|event| vec![event])).boxed(),
            &mut drained,
            cancel,
        )
        .await;
        (result, drained.finish)
    }
}

#[tokio::test(start_paused = true)]
async fn burst_batches_at_most_sixty_frames_per_second_and_flushes_during_pause() {
    // A millisecond clock tick delivers five provider tokens, for 5,000 tokens/s.
    const TICKS: u32 = 1000;
    const TOKEN: &str = "é";
    let part = TextPart::new();
    let trace = Trace::default();
    let start = Instant::now();
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let sent_in_stream = sent.clone();
    let deltas = stream::iter(0..TICKS)
        .then(move |tick| async move {
            tokio::time::sleep_until(start + Duration::from_millis(tick.into())).await;
        })
        .flat_map(|()| stream::iter([TOKEN; 5]))
        .map(move |token| {
            sent_in_stream.lock().unwrap().push(Instant::now());
            Ok(part.delta(token))
        });
    let end = stream::once(async move {
        tokio::time::sleep_until(start + Duration::from_millis(1100)).await;
        Ok(part.end())
    });
    let events = stream::once(async move { Ok(part.start()) })
        .chain(deltas)
        .chain(end);
    part.drain(&trace, None, events.boxed(), &CancellationToken::new())
        .await
        .0
        .unwrap();

    let sent = std::sync::Arc::try_unwrap(sent)
        .unwrap()
        .into_inner()
        .unwrap();
    let mut text = String::new();
    let mut delays = Vec::new();
    let mut frames = 0;
    let mut final_text = None;
    for (at, durable, event) in trace.0.into_inner().unwrap() {
        match event {
            Event::TextDelta { delta, .. } => {
                assert!(!durable);
                let count = delta.len() / TOKEN.len();
                if frames == 0 {
                    assert_eq!(at, sent[0]);
                }
                assert!(at < start + Duration::from_millis(1100));
                let offset = delays.len();
                delays.extend(
                    sent[offset..offset + count]
                        .iter()
                        .map(|sent_at| at - *sent_at),
                );
                text.push_str(&delta);
                frames += 1;
            }
            Event::TextReplace { text, .. } => {
                assert!(durable);
                final_text = Some(text);
            }
            _ => {}
        }
    }
    assert!(frames <= 60, "{frames} frames");
    assert_eq!(delays.len(), sent.len());
    assert!(delays.last().unwrap() <= &Duration::from_millis(18));
    delays.sort_unstable();
    let p99 = delays[(delays.len() * 99).div_ceil(100) - 1];
    assert!(p99 <= Duration::from_millis(100), "p99 = {p99:?}");
    assert_eq!(text, TOKEN.repeat(5000));
    assert_eq!(final_text.as_deref(), Some(text.as_str()));
}

struct Replace<'a> {
    trace: &'a Trace,
    observed: Mutex<Vec<(PartId, String)>>,
}

impl CompleteText for Replace<'_> {
    fn complete<'a>(
        &'a self,
        _: SessionId,
        _: MessageId,
        _: PartId,
        text: String,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            assert_eq!(text, "raw café");
            self.observed
                .lock()
                .unwrap()
                .extend(
                    self.trace.0.lock().unwrap().iter().filter_map(
                        |(_, durable, event)| match event {
                            Event::TextDelta { part, delta, .. } if !durable => {
                                Some((*part, delta.clone()))
                            }
                            _ => None,
                        },
                    ),
                );
            Some("clean 🌿".into())
        })
    }
}

#[tokio::test(start_paused = true)]
async fn completion_hook_yield_preserves_pacing_priority_inside_a_read() {
    struct SlowCompletion;

    impl CompleteText for SlowCompletion {
        fn complete<'a>(
            &'a self,
            _: SessionId,
            _: MessageId,
            _: PartId,
            _: String,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(async move {
                tokio::time::sleep(2 * LIVE_DELTA_INTERVAL).await;
                None
            })
        }
    }

    let a = TextPart::new();
    let b = TextPart {
        part: PartId::new(),
        ..a
    };
    let c = TextPart {
        part: PartId::new(),
        ..a
    };
    let events = vec![
        a.start(),
        b.start(),
        a.delta("first"),
        b.delta("due"),
        a.end(),
        c.start(),
    ];
    let trace = Trace::default();
    drain(
        &trace,
        Some(&SlowCompletion),
        a.session,
        a.message,
        stream::iter([Ok(events)]).boxed(),
        &mut CompleteBuilder::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    let live: Vec<_> = trace
        .0
        .into_inner()
        .unwrap()
        .into_iter()
        .filter_map(|(_, durable, event)| (!durable).then_some(event))
        .collect();
    assert_eq!(
        live,
        [
            a.start(),
            b.start(),
            a.delta("first"),
            a.end(),
            b.delta("due"),
            c.start()
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn replacement_follows_all_live_text() {
    let part = TextPart::new();
    let trace = Trace::default();
    let other = TextPart {
        part: PartId::new(),
        ..part
    };
    let hook = Replace {
        trace: &trace,
        observed: Mutex::default(),
    };
    let events = stream::iter([
        Ok(part.start()),
        Ok(other.start()),
        Ok(part.delta("raw ")),
        Ok(other.delta("still streaming")),
        Ok(part.delta("ca")),
        Ok(part.delta("fé")),
        Ok(part.end()),
    ]);
    part.drain(
        &trace,
        Some(&hook),
        events.boxed(),
        &CancellationToken::new(),
    )
    .await
    .0
    .unwrap();

    assert_eq!(
        hook.observed.into_inner().unwrap(),
        [(part.part, "raw ".into()), (part.part, "café".into())]
    );
    let fragments: Vec<_> = trace
        .0
        .into_inner()
        .unwrap()
        .into_iter()
        .filter_map(|(_, durable, event)| match event {
            Event::TextDelta { delta, .. } => Some((durable, delta)),
            Event::TextReplace { text, .. } => Some((durable, text)),
            _ => None,
        })
        .collect();
    assert_eq!(
        fragments,
        [
            (false, "raw ".into()),
            (false, "café".into()),
            (false, "clean 🌿".into()),
            (false, "still streaming".into()),
            (true, "clean 🌿".into()),
            (true, "still streaming".into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn tool_request_supersedes_buffered_input() {
    let ids = TextPart::new();
    let TextPart {
        session,
        message,
        part,
    } = ids;
    let call = ToolCallId::new();
    let name = ToolName::new("read");
    let input = serde_json::json!({"path": "café"});
    let mut events = vec![Ok(Event::ToolInputStart {
        session,
        message,
        part,
        call,
        name: name.clone(),
    })];
    events.extend(["{", "\"path\":", "\"café\"}"].map(|delta| {
        Ok(Event::ToolInputDelta {
            session,
            message,
            part,
            call,
            name: name.clone(),
            delta: delta.into(),
        })
    }));
    events.push(Ok(Event::ToolCallRequested {
        session,
        message,
        part,
        call,
        name,
        input: input.clone(),
        provider_data: None,
    }));
    let trace = Trace::default();
    ids.drain(
        &trace,
        None,
        stream::iter(events).boxed(),
        &CancellationToken::new(),
    )
    .await
    .0
    .unwrap();

    let trace = trace.0.into_inner().unwrap();
    assert!(matches!(trace.as_slice(), [
        (_, false, Event::ToolInputStart { .. }),
        (_, false, Event::ToolInputDelta { delta: first, .. }),
        (_, true, Event::ToolInputStart { .. }),
        (_, true, Event::ToolCallRequested { input: requested, .. }),
    ] if first == "{" && *requested == input));
}

#[tokio::test(start_paused = true)]
async fn tool_fan_out_keeps_live_appends_paced_and_requests_every_call() {
    // One read per call, 2,560 calls within about half a second.
    const CALLS: u32 = 2560;
    let TextPart {
        session, message, ..
    } = TextPart::new();
    let start = Instant::now();
    let reads = stream::iter(0..CALLS).then(move |index| async move {
        tokio::time::sleep_until(start + Duration::from_micros(u64::from(index) * 200)).await;
        let (part, call, name) = (PartId::new(), ToolCallId::new(), ToolName::new("read"));
        let delta = |delta: &str| Event::ToolInputDelta {
            session,
            message,
            part,
            call,
            name: name.clone(),
            delta: delta.into(),
        };
        Ok(vec![
            Event::ToolInputStart {
                session,
                message,
                part,
                call,
                name: name.clone(),
            },
            delta("{\"path\":"),
            delta(&format!("\"{index}\"}}")),
            Event::ToolCallRequested {
                session,
                message,
                part,
                call,
                name: name.clone(),
                input: serde_json::json!({ "path": index.to_string() }),
                provider_data: None,
            },
        ])
    });
    let trace = Trace::default();
    let mut drained = CompleteBuilder::default();
    drain(
        &trace,
        None,
        session,
        message,
        reads.boxed(),
        &mut drained,
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    let appends: Vec<_> = trace
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, durable, event)| !durable && matches!(event, Event::ToolInputDelta { .. }))
        .map(|(at, ..)| *at)
        .collect();
    assert!(!appends.is_empty());
    assert!(
        appends
            .windows(2)
            .all(|pair| pair[1] - pair[0] >= LIVE_DELTA_INTERVAL),
        "{} live input appends were not paced",
        appends.len()
    );
    let requested = trace
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, durable, event)| *durable && matches!(event, Event::ToolCallRequested { .. }))
        .count();
    assert_eq!(requested, CALLS as usize);
    assert_eq!(drained.tool_calls.len(), CALLS as usize);
    assert!(drained.tool_calls.iter().enumerate().all(|(index, call)| {
        call.raw_input.as_deref() == Some(format!("{{\"path\":\"{index}\"}}").as_str())
    }));
}

#[tokio::test(start_paused = true)]
async fn cancel_and_provider_error_flush_the_batch_and_open_parts() {
    for cancelled in [true, false] {
        let ids = TextPart::new();
        let TextPart {
            session,
            message,
            part,
        } = ids;
        let tool = PartId::new();
        let reasoning = PartId::new();
        let call = ToolCallId::new();
        let name = ToolName::new("read");
        let start = Event::ToolInputStart {
            session,
            message,
            part: tool,
            call,
            name: name.clone(),
        };
        let request = Event::ToolCallRequested {
            session,
            message,
            part: tool,
            call,
            name,
            input: serde_json::json!({"path": "a.txt"}),
            provider_data: None,
        };
        let think = Event::ReasoningStart {
            session,
            message,
            part: reasoning,
            reason: None,
        };
        let trace = Trace::default();
        let cancel = CancellationToken::new();
        let cancel_in_stream = cancel.clone();
        let events = stream::iter([
            Ok(ids.start()),
            Ok(ids.delta("first")),
            Ok(ids.delta("尾")),
            Ok(start.clone()),
            Ok(think.clone()),
            Ok(Event::ReasoningDelta {
                session,
                message,
                part: reasoning,
                delta: "thinking".into(),
            }),
            Ok(request.clone()),
        ])
        .chain(stream::once(async move {
            if cancelled {
                cancel_in_stream.cancel();
                tokio::task::yield_now().await;
                futures::future::pending().await
            } else {
                Err(ProviderError::StreamInterrupted("test".into()))
            }
        }));
        let (result, finish) = ids.drain(&trace, None, events.boxed(), &cancel).await;
        assert_eq!(result.is_ok(), cancelled);
        assert_eq!(finish, cancelled.then_some(FinishReason::Cancelled));

        assert_eq!(trace.1.load(Ordering::Relaxed), 1);
        let (durable, live): (Vec<_>, Vec<_>) = trace
            .0
            .into_inner()
            .unwrap()
            .into_iter()
            .partition(|(_, durable, _)| *durable);
        assert!(matches!(live.as_slice(), [
            (_, _, Event::TextStart { .. }),
            (_, _, Event::TextDelta { delta: first, .. }),
            (_, _, Event::TextDelta { delta: tail, .. }),
            (_, _, Event::ToolInputStart { .. }),
            (_, _, Event::ReasoningStart { .. }),
            (_, _, Event::ReasoningDelta { .. }),
        ] if first == "first" && tail == "尾"));
        let durable: Vec<_> = durable.into_iter().map(|(_, _, event)| event).collect();
        assert_eq!(
            durable,
            [
                ids.start(),
                start,
                think,
                request,
                Event::TextReplace {
                    session,
                    message,
                    part,
                    text: "first尾".into()
                },
                ids.end(),
                Event::ReasoningReplace {
                    session,
                    message,
                    part: reasoning,
                    text: "thinking".into()
                },
                Event::ReasoningEnd {
                    session,
                    message,
                    part: reasoning,
                    provider_data: None
                },
            ]
        );
        let started = Event::MessageStarted {
            session,
            message,
            role: Role::Assistant,
            agent: None,
            model: None,
        };
        let fold_order = |events: Vec<Event>| {
            let envelopes: Vec<_> = std::iter::once(started.clone())
                .chain(events)
                .enumerate()
                .map(|(idx, event)| hya_native_v3_wire::domain::Envelope {
                    seq: hya_native_v3_wire::domain::EventSeq(idx as u64 + 1),
                    ts_millis: 0,
                    event,
                })
                .collect();
            hya_native_v3_wire::domain::Projection::from_events(&envelopes)
                .session
                .messages[0]
                .parts
                .iter()
                .map(hya_native_v3_wire::domain::PartProjection::id)
                .collect::<Vec<_>>()
        };
        let live_order = fold_order(live.into_iter().map(|(_, _, event)| event).collect());
        assert_eq!(live_order, [part, tool, reasoning]);
        assert_eq!(fold_order(durable), live_order);
    }
}

#[tokio::test(start_paused = true)]
async fn interleaved_parts_share_one_paced_stream() {
    let first = TextPart::new();
    let second = TextPart {
        part: PartId::new(),
        ..first
    };
    let trace = Trace::default();
    let start = Instant::now();
    let deltas = stream::iter(0..1000)
        .then(move |tick| async move {
            tokio::time::sleep_until(start + Duration::from_millis(tick)).await;
            [
                Ok(first.delta(if tick % 2 == 0 { "é" } else { "a" })),
                Ok(second.delta(if tick % 2 == 0 { "尾" } else { "b" })),
            ]
        })
        .flat_map(stream::iter);
    let ends = stream::once(async move {
        tokio::time::sleep_until(start + Duration::from_millis(1100)).await;
        [Ok(first.end()), Ok(second.end())]
    })
    .flat_map(stream::iter);
    let events = stream::iter([Ok(first.start()), Ok(second.start())])
        .chain(deltas)
        .chain(ends);
    first
        .drain(&trace, None, events.boxed(), &CancellationToken::new())
        .await
        .0
        .unwrap();

    let expected = ["éa".repeat(500), "尾b".repeat(500)];
    let mut text = [String::new(), String::new()];
    let mut ended = [false, false];
    let mut last = None;
    let mut frames = 0;
    for (at, durable, event) in trace.0.into_inner().unwrap() {
        match event {
            Event::TextDelta { part, delta, .. } => {
                assert!(!durable);
                let index = usize::from(part == second.part);
                assert!(!ended[index]);
                assert!(at < start + Duration::from_millis(1100));
                if let Some(previous) = last {
                    assert!(at - previous >= Duration::from_millis(17));
                }
                last = Some(at);
                frames += u32::from(at - start < Duration::from_secs(1));
                text[index].push_str(&delta);
            }
            Event::TextReplace {
                part,
                text: persisted,
                ..
            } => {
                let index = usize::from(part == second.part);
                assert!(durable);
                assert_eq!(persisted, expected[index]);
                assert_eq!(text[index], persisted);
                ended[index] = true;
            }
            _ => {}
        }
    }
    assert!(frames <= 60, "{frames} frames in the first second");
    assert_eq!(ended, [true, true]);
}

#[tokio::test(start_paused = true)]
async fn interleaved_live_starts_follow_the_buffered_tail() {
    let text = TextPart::new();
    let other = PartId::new();
    let trace = Trace::default();
    let events = stream::iter([
        Ok(text.start()),
        Ok(text.delta("first")),
        Ok(text.delta(" café")),
        Ok(Event::ToolInputStart {
            session: text.session,
            message: text.message,
            part: other,
            call: ToolCallId::new(),
            name: ToolName::new("read"),
        }),
        Ok(text.delta(" 尾")),
        Ok(Event::ReasoningStart {
            session: text.session,
            message: text.message,
            part: PartId::new(),
            reason: None,
        }),
    ]);
    text.drain(&trace, None, events.boxed(), &CancellationToken::new())
        .await
        .0
        .unwrap();

    let trace = trace.0.into_inner().unwrap();
    assert!(matches!(&trace[..6], [
        (_, false, Event::TextStart { .. }),
        (_, false, Event::TextDelta { delta: first, .. }),
        (_, false, Event::TextDelta { delta: before_tool, .. }),
        (_, false, Event::ToolInputStart { .. }),
        (_, false, Event::TextDelta { delta: before_reasoning, .. }),
        (_, false, Event::ReasoningStart { .. }),
    ] if first == "first" && before_tool == " café" && before_reasoning == " 尾"));
}

#[tokio::test]
async fn cancellation_inside_request_commit_skips_inline_tools() {
    use crate::core_kernel::kernel::{Scope, ToolGate, WorkspaceWatches, execute_calls};
    use crate::store::SessionStore;

    struct CancelDuringCommit<'a> {
        store: &'a SessionStore,
        cancel: &'a CancellationToken,
    }
    impl Emit for CancelDuringCommit<'_> {
        fn emit<'a>(
            &'a self,
            session: SessionId,
            events: Vec<Event>,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.store.append_events(session, events).await?;
                Ok(())
            })
        }

        fn emit_before_tools<'a>(
            &'a self,
            session: SessionId,
            events: Vec<Event>,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.cancel.cancel();
                self.emit(session, events).await
            })
        }

        fn live(&self, _: Event) {}
    }

    struct NoExternalTools;
    impl ToolGate for NoExternalTools {
        fn execute_step<'a>(
            &'a mut self,
            _: Vec<ToolCall>,
            _: Vec<Event>,
            _: bool,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move { panic!("unexpected external tool") })
        }
    }

    let store = SessionStore::connect_memory().await.unwrap();
    let cancel = CancellationToken::new();
    let emit = CancelDuringCommit {
        store: &store,
        cancel: &cancel,
    };
    let TextPart {
        session,
        message,
        part,
    } = TextPart::new();
    let call = ToolCallId::new();
    let request = Event::ToolCallRequested {
        session,
        message,
        part,
        call,
        name: ToolName::new("todo"),
        input: serde_json::json!({"ops": [{"op": "add", "text": "must not run"}]}),
        provider_data: None,
    };
    let mut drained = CompleteBuilder::default();
    drain(
        &emit,
        None,
        session,
        message,
        stream::iter([Ok(vec![request.clone()])]).boxed(),
        &mut drained,
        &cancel,
    )
    .await
    .unwrap();
    assert!(cancel.is_cancelled());
    assert_eq!(drained.tool_calls.len(), 1);
    let scope = Scope {
        watches: &WorkspaceWatches::default(),
        store: &store,
        emit: &emit,
        complete: None,
        provider: &crate::provider::ProviderRouter::new(),
        session,
        message,
    };
    execute_calls(
        &scope,
        &ModelRef::new("fake"),
        crate::tool::rewrite::DEFAULT_COMPACT_MAX_CONTEXT,
        &mut NoExternalTools,
        drained.tool_calls,
        &cancel,
        None,
    )
    .await
    .unwrap();
    let events: Vec<_> = store
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .map(|env| env.event)
        .collect();
    assert_eq!(events, [request]);
}
