//! E6 measures event hub fan-out with one subscriber per session.

use super::*;
use hya_engine::{AgentCatalog, AgentSpec, EventBus, RuntimeRegistry, SessionEngine};
use hya_proto::{AgentName, Event, MessageId, ModelRef, PartId};
use hya_provider::ProviderRouter;
use hya_tool::{PermissionPlane, PermissionRules};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

async fn state() -> crate::AppState {
    let catalog = hya_bundle::BundleCatalog::from_prepared(&[]).unwrap();
    let runtime = RuntimeRegistry::from_snapshot(
        hya_tool::ToolRegistry::default().snapshot(),
        Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
    );
    let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new()),
        Arc::new(runtime),
        permission,
        EventBus::default(),
    );
    crate::AppState::new(
        Arc::new(engine),
        Arc::new(AgentSpec {
            name: AgentName::new("test"),
            model: ModelRef::new("fake"),
            system_prompt: String::new(),
            workdir: std::env::temp_dir(),
            reasoning: None,
        }),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf-verify harness"]
async fn hub_cost_per_event() {
    let events: u64 = std::env::var("PERF_EVENTS").map_or(100_000, |v| v.parse().unwrap());
    let counts = std::env::var("PERF_SUBS").unwrap_or_else(|_| "1,10,100,1000".into());
    for subscribers in counts.split(',').map(|v| v.parse::<usize>().unwrap()) {
        for rep in 0..5 {
            let app = state().await;
            let st = app.server_state();
            let sessions = (0..subscribers)
                .map(|_| SessionId::new())
                .collect::<Vec<_>>();
            let delivered = Arc::new(AtomicU64::new(0));
            let per_sub = Arc::new(
                (0..subscribers)
                    .map(|_| AtomicU64::new(0))
                    .collect::<Vec<_>>(),
            );
            let resyncs = Arc::new(AtomicU64::new(0));
            let tasks = sessions
                .iter()
                .enumerate()
                .map(|(j, session)| {
                    let per_sub = per_sub.clone();
                    let stream = frame_stream(
                        st.clone(),
                        StreamScope::session(*session, false),
                        0,
                        false,
                        None,
                    );
                    let (delivered, resyncs) = (delivered.clone(), resyncs.clone());
                    tokio::spawn(async move {
                        let mut stream = Box::pin(stream);
                        while let Some(frame) = stream.next().await {
                            if matches!(frame.frame.frame, Some(pb::stream_frame::Frame::Resync(_)))
                            {
                                resyncs.fetch_add(1, Ordering::Relaxed);
                            } else {
                                delivered.fetch_add(1, Ordering::Relaxed);
                                per_sub[j].fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    })
                })
                .collect::<Vec<_>>();
            // Isolated subscriber scan: the per-event mutex section.
            let scan_n = 20_000_u64;
            let scan_started = Instant::now();
            for i in 0..scan_n {
                std::hint::black_box(st.frames.wants_engine(
                    u64::MAX,
                    Some(sessions[(i as usize) % subscribers]),
                    0,
                    ListEvent::Never,
                ));
            }
            let scan_ns = scan_started.elapsed().as_nanos() as f64 / scan_n as f64;
            let (message, part) = (MessageId::new(), PartId::new());
            let conv0 = st.stream_conversions.load(Ordering::Relaxed);
            let started = Instant::now();
            for i in 0..events {
                // Every subscriber filters every frame: bound the slowest one's backlog
                // (round-robin, so S * min(delivered) events are behind all of them)
                // well inside the 8,192-frame broadcast so the measure is cost, not lag.
                if i % 64 == 0 {
                    loop {
                        let min = per_sub
                            .iter()
                            .map(|d| d.load(Ordering::Relaxed))
                            .min()
                            .unwrap();
                        if i <= subscribers as u64 * min + 4096 || started.elapsed().as_secs() > 120
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                }
                let session = sessions[(i as usize) % subscribers];
                st.engine.bus().publish(hya_proto::Envelope {
                    seq: hya_proto::EventSeq(0),
                    ts_millis: 0,
                    event: Event::TextDelta {
                        session,
                        message,
                        part,
                        delta: " tok".into(),
                    },
                });
            }
            while delivered.load(Ordering::Relaxed) < events && resyncs.load(Ordering::Relaxed) == 0
            {
                if started.elapsed().as_secs() > 120 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let secs = started.elapsed().as_secs_f64();
            println!(
                "E6 subscribers={subscribers} rep={rep} events={events} us_per_event={:.2} events_per_s={:.0} scan_ns_per_event={scan_ns:.0} delivered={} resyncs={} conversions={}",
                secs / events as f64 * 1e6,
                events as f64 / secs,
                delivered.load(Ordering::Relaxed),
                resyncs.load(Ordering::Relaxed),
                st.stream_conversions.load(Ordering::Relaxed) - conv0,
            );
            let received = delivered.load(Ordering::Relaxed);
            let lost = resyncs.load(Ordering::Relaxed);
            app.shutdown().await;
            for task in tasks {
                task.abort();
                let _ = task.await;
            }
            assert_eq!(lost, 0, "a subscriber lagged");
            assert_eq!(received, events, "the hub did not deliver all events");
        }
    }
}
