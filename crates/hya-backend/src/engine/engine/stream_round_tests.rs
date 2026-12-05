#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(target_os = "linux")]
use std::time::Duration;

use crate::tool::host_runtime::NativeHook;
use futures::{StreamExt, stream};
use hya_native_v3_wire::domain::{Envelope, MessageId, ModelRef, PartId};
#[cfg(target_os = "linux")]
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::engine::engine::read_in_code_tests::engine;
use crate::engine::hooks::{
    HookChain, HookEntry, HookPoint, publish_counts::*, replace_activation_hooks,
    scope_optional_activation_hooks,
};
use crate::engine::runtime_registry::{RuntimeSource, RuntimeSourceId};

#[derive(Default)]
struct Plugin(AtomicUsize);

impl NativeHook for Plugin {
    fn id(&self) -> &str {
        "round-cpu"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::EventObserve]
    }

    fn on_event(&self, envelope: &Envelope) {
        if envelope.seq.0 == 0 && matches!(envelope.event, Event::TextDelta { .. }) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn publish_plugin(engine: &SessionEngine, revision: u8, plugin: &Arc<Plugin>) {
    engine
        .runtime
        .refresh(|candidate| {
            candidate.upsert_sources(vec![
                RuntimeSource::new(
                    RuntimeSourceId::plugin("round-cpu"),
                    [revision; 32],
                    Arc::new(()),
                    Vec::new(),
                )
                .with_hooks(plugin.clone()),
            ])
        })
        .unwrap();
}

fn lookup_counts() -> [usize; 4] {
    [
        PLUGIN_LOCKS.get(),
        ACTIVATION_LOCKS.get(),
        CAPTURE_LOCKS.get(),
        CHAIN_BUILDS.get(),
    ]
}

#[tokio::test]
async fn steady_live_publishing_skips_hook_lookups_and_refreshes_on_publication() {
    let engine = engine().await;
    let plugin = Arc::new(Plugin::default());
    let replacement = Arc::new(Plugin::default());
    let activation = Arc::new(Plugin::default());
    publish_plugin(&engine, 1, &plugin);
    let session = SessionId::new();
    let emit = TurnEmit::new(&engine, None, session);
    let mut subscriber = engine.bus().subscribe_stream();
    let event = Event::TextDelta {
        session,
        message: MessageId::new(),
        part: PartId::new(),
        delta: "token".into(),
    };
    scope_optional_activation_hooks(session, None, async {
        let [global, active, captured, builds] = lookup_counts();
        emit.live(event.clone());
        assert_eq!(
            lookup_counts(),
            [global + 1, active + 1, captured + 1, builds]
        );
        let warmed = lookup_counts();
        for _ in 0..64 {
            emit.live(event.clone());
            assert_eq!(subscriber.try_recv().unwrap().event, event);
        }
        assert_eq!(lookup_counts(), warmed);
        engine.flush_event_observers().await;
        assert_eq!(plugin.0.load(Ordering::Relaxed), 65);

        publish_plugin(&engine, 2, &replacement);
        emit.live(event.clone());
        engine.flush_event_observers().await;
        assert_eq!(plugin.0.load(Ordering::Relaxed), 65);
        assert_eq!(replacement.0.load(Ordering::Relaxed), 1);

        let chain = Arc::new(HookChain::new(vec![
            HookEntry::new(activation.clone()).with_live_events(),
        ]));
        replace_activation_hooks(session, Some(chain));
        emit.live(event.clone());
        engine.flush_event_observers().await;
        assert_eq!(activation.0.load(Ordering::Relaxed), 1);
        replace_activation_hooks(session, None);
        emit.live(event);
        engine.flush_event_observers().await;
        assert_eq!(activation.0.load(Ordering::Relaxed), 1);
        assert_eq!(replacement.0.load(Ordering::Relaxed), 3);
    })
    .await;
    assert_eq!(engine.dropped_observer_events(), (0, 0));
}

#[tokio::test]
async fn stalled_round_releases_removed_plugin_at_publication() {
    let engine = engine().await;
    let plugin = Arc::new(Plugin::default());
    let owner = Arc::new(());
    let weak_owner = Arc::downgrade(&owner);
    let id = RuntimeSourceId::plugin("stalled-round");
    engine
        .runtime
        .refresh(|candidate| {
            candidate.upsert_sources(vec![
                RuntimeSource::new(id.clone(), [1; 32], owner, Vec::new())
                    .with_hooks(plugin.clone()),
            ])
        })
        .unwrap();

    let session = SessionId::new();
    let message = MessageId::new();
    let part = PartId::new();
    let emit = TurnEmit::new(&engine, None, session);
    let reads = stream::iter([Ok(vec![
        Event::TextStart {
            session,
            message,
            part,
        },
        Event::TextDelta {
            session,
            message,
            part,
            delta: "before stall".into(),
        },
    ])])
    .chain(stream::pending())
    .boxed();
    let model = ModelRef::new("stalled-round");
    let cancel = CancellationToken::new();
    let mut round = std::pin::pin!(crate::core_kernel::kernel::round::collect_batches(
        &emit, None, session, message, 0, &model, reads, &cancel,
    ));
    assert!(futures::poll!(&mut round).is_pending());
    engine.flush_event_observers().await;
    assert_eq!(plugin.0.load(Ordering::Relaxed), 1);
    assert!(weak_owner.upgrade().is_some());

    engine
        .runtime
        .refresh(|candidate| {
            candidate.remove_sources(&[id].into());
            Ok(())
        })
        .unwrap();
    assert!(weak_owner.upgrade().is_none());
    assert!(futures::poll!(&mut round).is_pending());
}

#[tokio::test]
async fn round_timestamps_live_frames_instead_of_input_deltas() {
    const DELTAS: usize = 512;
    let engine = engine().await;
    let plugin = Arc::new(Plugin::default());
    publish_plugin(&engine, 1, &plugin);
    let session = SessionId::new();
    let message = MessageId::new();
    let part = PartId::new();
    let emit = TurnEmit::new(&engine, None, session);
    let mut subscriber = engine.bus().subscribe_stream();
    let mut read = vec![Event::TextStart {
        session,
        message,
        part,
    }];
    read.extend((0..DELTAS).map(|_| Event::TextDelta {
        session,
        message,
        part,
        delta: "x".into(),
    }));
    read.push(Event::TextEnd {
        session,
        message,
        part,
    });
    let before = LIVE_CLOCKS.get();
    // Pause only while draining the scripted read. SQLite uses real worker threads.
    tokio::time::pause();
    let stream = stream::iter([Ok(read)])
        .chain(stream::poll_fn(|_| {
            tokio::time::resume();
            std::task::Poll::Ready(None)
        }))
        .boxed();
    let result = crate::core_kernel::kernel::round::collect_batches(
        &emit,
        None,
        session,
        message,
        0,
        &ModelRef::new("round-cpu"),
        stream,
        &CancellationToken::new(),
    )
    .await;
    assert!(result.is_ok());
    let clock_reads = LIVE_CLOCKS.get() - before;
    let mut live = Vec::new();
    let mut durable = Vec::new();
    while let Ok(envelope) = subscriber.try_recv() {
        if envelope.seq.0 == 0 {
            assert!(envelope.ts_millis > 0);
            live.push(envelope.event);
        } else {
            durable.push(envelope.event);
        }
    }
    let (first, tail) = match live.as_slice() {
        [
            Event::TextStart { .. },
            Event::TextDelta { delta: first, .. },
            Event::TextDelta { delta: tail, .. },
            Event::TextEnd { .. },
        ] => (first, tail),
        _ => panic!("unexpected live frames: {live:?}"),
    };
    assert_eq!(first.len(), 1);
    assert_eq!(tail.len(), DELTAS - 1);
    assert_eq!(clock_reads, live.len());
    assert!(matches!(durable.as_slice(), [
        Event::TextStart { .. }, Event::TextReplace { text, .. }, Event::TextEnd { .. },
    ] if text == &"x".repeat(DELTAS)));
}

#[cfg(target_os = "linux")]
fn process_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // clock_gettime writes to the valid timespec provided here.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) },
        0
    );
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "paced release CPU benchmark; run alone"]
async fn round_emit_cpu_at_5000_tokens_per_second() {
    const READS: usize = 500;
    const TOKENS_PER_READ: usize = 10;
    const TOKENS: usize = READS * TOKENS_PER_READ;
    const READ_PERIOD: Duration = Duration::from_millis(2);
    let text = Arc::new(" token".repeat(TOKENS_PER_READ));

    for sample in 0..5 {
        let engine = engine().await;
        let plugin = Arc::new(Plugin::default());
        publish_plugin(&engine, 1, &plugin);

        let session = SessionId::new();
        let message = MessageId::new();
        let part = PartId::new();
        let emit = TurnEmit::new(&engine, None, session);
        let mut readers = Vec::new();
        for _ in 0..8 {
            let mut rx = engine.bus().subscribe_stream();
            readers.push(tokio::spawn(async move {
                let mut received = String::new();
                let mut frames = 0;
                loop {
                    let env = rx.recv().await.unwrap();
                    match env.event {
                        Event::TextDelta { delta, .. } if env.seq.0 == 0 => {
                            received.push_str(&delta);
                            frames += 1;
                        }
                        Event::TextEnd { .. } if env.seq.0 != 0 => return (received, frames),
                        _ => {}
                    }
                }
            }));
        }
        let start = Instant::now();
        let cpu = process_cpu();
        let text = Arc::clone(&text);
        let reads = stream::iter(1..=READS).then(move |read| {
            let text = Arc::clone(&text);
            async move {
                tokio::time::sleep_until(start + READ_PERIOD * read as u32).await;
                Ok(vec![Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: text.as_ref().clone(),
                }])
            }
        });
        let events = stream::iter([Ok(vec![Event::TextStart {
            session,
            message,
            part,
        }])])
        .chain(reads)
        .chain(stream::iter([Ok(vec![Event::TextEnd {
            session,
            message,
            part,
        }])]));
        let result = crate::core_kernel::kernel::round::collect_batches(
            &emit,
            None,
            session,
            message,
            0,
            &ModelRef::new("round-cpu"),
            events.boxed(),
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_ok());
        let mut frames = 0;
        for reader in readers {
            let (received, count) = reader.await.unwrap();
            assert_eq!(received, " token".repeat(TOKENS));
            frames = count;
        }
        engine.flush_event_observers().await;
        let cpu = process_cpu() - cpu;
        let wall = start.elapsed();
        assert_eq!(engine.dropped_observer_events(), (0, 0));
        assert_eq!(plugin.0.load(Ordering::Relaxed), frames);
        assert!(wall.as_secs_f64() <= 1.10, "pacing overrun: {wall:?}");
        println!(
            "sample={sample} tokens={TOKENS} frames={frames} cpu_ns_per_token={:.1} wall_ms={:.2} cpu_share_percent={:.3}",
            cpu.as_nanos() as f64 / TOKENS as f64,
            wall.as_secs_f64() * 1e3,
            cpu.as_secs_f64() / wall.as_secs_f64() * 100.,
        );
    }
}
