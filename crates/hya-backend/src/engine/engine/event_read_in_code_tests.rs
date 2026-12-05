#![allow(clippy::unwrap_used)]

use super::*;
use crate::engine::engine::read_in_code_tests::engine;
use crate::engine::hooks::{HookEntry, HookPoint};
use crate::tool::host_runtime::NativeHook;
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::{MessageId, PartId};
use std::cell::Cell;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Check,
    Bus,
    Dispatch,
}

thread_local! {
    static PHASE: Cell<Option<Phase>> = const { Cell::new(None) };
    static ELAPSED: Cell<f64> = const { Cell::new(0.) };
}

pub(super) fn start(phase: Phase) -> Option<Instant> {
    (PHASE.get() == Some(phase)).then(Instant::now)
}

pub(super) fn end(start: Option<Instant>) {
    if let Some(start) = start {
        let elapsed = start.elapsed().as_secs_f64();
        ELAPSED.set(ELAPSED.get() + elapsed);
    }
}

#[derive(Default)]
pub(super) struct Observer(pub(super) AtomicUsize);
impl NativeHook for Observer {
    fn id(&self) -> &str {
        "baseline-observer"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::EventObserve]
    }
    fn on_event(&self, env: &Envelope) {
        black_box(env);
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn frame(session: String, payload: pb::stream_event::Payload) -> pb::StreamFrame {
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq: 0,
            session,
            time_recorded: None,
            payload: Some(payload),
        })),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "serial release baseline"]
async fn read_in_code_event_publish() {
    const COUNT: usize = 16384;
    for sample in 0..5 {
        for active in [false, true] {
            for subscribers in [1, 8] {
                let mut check_ns = 0.;
                let mut bus_ns = 0.;
                let mut dispatch_ns = 0.;
                let mut producer_ns = 0.;
                let mut drained_wall_ns = 0.;
                // Each phase gets its own replay. The aggregate pass has no active phase timer.
                for phase in [
                    None,
                    Some(Phase::Check),
                    Some(Phase::Bus),
                    Some(Phase::Dispatch),
                ] {
                    if phase == Some(Phase::Dispatch) && !active {
                        continue;
                    }
                    let mut engine = engine().await;
                    engine.bus = crate::engine::EventBus::new(COUNT);
                    let observer = Arc::new(Observer::default());
                    if active {
                        Arc::make_mut(&mut engine.hooks)
                            .push(HookEntry::new(observer.clone()).with_live_events());
                    }
                    let session = SessionId::new();
                    let message = MessageId::new();
                    let part = PartId::new();
                    let ready = Arc::new(tokio::sync::Barrier::new(subscribers + 1));
                    let mut readers = Vec::new();
                    for _ in 0..subscribers {
                        let mut rx = engine.bus.subscribe_stream();
                        let ready = Arc::clone(&ready);
                        readers.push(tokio::spawn(async move {
                            use pb::stream_event::Payload;
                            let mut mirror = hya_api::sdk::SessionMirror::default();
                            mirror.apply(&frame(
                                session.to_string(),
                                Payload::MessageStarted(pb::MessageStarted {
                                    message: message.to_string(),
                                    role: pb::Role::Assistant as i32,
                                    ..Default::default()
                                }),
                            ));
                            mirror.apply(&frame(
                                session.to_string(),
                                Payload::PartStarted(pb::PartStarted {
                                    message: message.to_string(),
                                    part: part.to_string(),
                                    kind: "text".into(),
                                    ..Default::default()
                                }),
                            ));
                            ready.wait().await;
                            for _ in 0..COUNT {
                                let envelope = rx.recv().await.unwrap();
                                let Event::TextDelta {
                                    session,
                                    message,
                                    part,
                                    delta,
                                } = envelope.event
                                else {
                                    panic!("expected delta");
                                };
                                let frame = frame(
                                    session.to_string(),
                                    Payload::PartAppended(pb::PartAppended {
                                        message: message.to_string(),
                                        part: part.to_string(),
                                        text_delta: delta,
                                    }),
                                );
                                assert!(!mirror.apply(&frame));
                            }
                            let view = mirror.message(&message.to_string()).unwrap();
                            let Some(pb::part_info::Kind::Text(text)) = &view.parts[0].kind else {
                                panic!("expected text part");
                            };
                            assert_eq!(text.text, "x".repeat(COUNT * 32));
                        }));
                    }
                    let event = Event::TextDelta {
                        session,
                        message,
                        part,
                        delta: "x".repeat(32),
                    };
                    ready.wait().await;
                    PHASE.set(phase);
                    ELAPSED.set(0.);
                    let wall = Instant::now();
                    for _ in 0..COUNT {
                        engine.publish_live(event.clone());
                    }
                    let producer = wall.elapsed();
                    PHASE.set(None);
                    let ns = 1e9 / COUNT as f64;
                    let phase_ns = ELAPSED.get() * ns;
                    for reader in readers {
                        reader.await.unwrap();
                    }
                    engine.flush_event_observers().await;
                    assert_eq!(
                        observer.0.load(Ordering::Relaxed),
                        if active {
                            COUNT - engine.dropped_observer_events().0 as usize
                        } else {
                            0
                        }
                    );
                    match phase {
                        None => {
                            producer_ns = producer.as_secs_f64() * ns;
                            drained_wall_ns = wall.elapsed().as_secs_f64() * ns;
                        }
                        Some(Phase::Check) => check_ns = phase_ns,
                        Some(Phase::Bus) => bus_ns = phase_ns,
                        Some(Phase::Dispatch) => dispatch_ns = phase_ns,
                    }
                }
                println!(
                    "publish sample={sample} active={active} subscribers={subscribers} check_ns={check_ns:.3} bus_ns={bus_ns:.3} dispatch_ns={dispatch_ns:.3} producer_ns={producer_ns:.3} drained_wall_ns={drained_wall_ns:.3}"
                );
            }
        }
    }
}
