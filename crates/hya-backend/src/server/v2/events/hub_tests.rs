use std::time::Duration;

use tokio::sync::Notify;

use futures::task::{ArcWake, waker};
use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, MessageId, PartId, SessionKind};

use super::*;
use crate::server::v2::events::fanout_tests::state;

#[derive(Default)]
struct WakeCount(AtomicU64);

impl ArcWake for WakeCount {
    fn wake_by_ref(this: &Arc<Self>) {
        this.0.fetch_add(1, Ordering::Relaxed);
    }
}

struct Probe {
    subscription: Subscription,
    wakes: Arc<WakeCount>,
}

impl Probe {
    fn new(hub: &FrameHub, scope: StreamScope) -> Self {
        let subscription = hub.register(scope, 0);
        let wakes = Arc::new(WakeCount::default());
        subscription.subscriber.inbox.lock().unwrap().ready = Some(waker(wakes.clone()));
        Self {
            subscription,
            wakes,
        }
    }

    fn count(&self) -> u64 {
        self.wakes.0.load(Ordering::Relaxed)
    }

    async fn wait_for(&self, count: u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.count() < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(self.count(), count);
    }

    fn pop(&self, notice: bool) -> Option<Delivery> {
        let mut inbox = self.subscription.subscriber.inbox.lock().unwrap();
        let frame = if notice {
            inbox.pop_notice()
        } else {
            inbox.frames.pop()
        };
        inbox.ready = Some(waker(self.wakes.clone()));
        frame
    }

    fn next(&self, notice: bool) -> Arc<SharedFrame> {
        let Some(Delivery::Frame(frame)) = self.pop(notice) else {
            panic!("expected a routed frame");
        };
        frame
    }
}

fn publish(st: &ServerState, seq: u64, event: Event) {
    st.engine.bus().publish(Envelope {
        seq: EventSeq(seq),
        ts_millis: 0,
        event,
    });
}

fn delta(session: SessionId) -> Event {
    Event::TextDelta {
        session,
        message: MessageId::new(),
        part: PartId::new(),
        delta: " tok".into(),
    }
}

fn created(st: &ServerState, session: SessionId, parent: Option<SessionId>) -> Event {
    Event::SessionCreated {
        session,
        parent,
        agent: st.agent.name.clone(),
        model: st.agent.model.clone(),
        workdir: st.agent.workdir.display().to_string(),
        project: None,
        kind: SessionKind::Project,
    }
}

#[tokio::test]
async fn thousand_session_routes_wake_only_the_match_and_unsubscribe_on_drop() {
    let app = state().await;
    let st = app.server_state();
    let mut sessions = (0..1_000)
        .map(|_| {
            let session = SessionId::new();
            (
                session,
                Probe::new(&st.frames, StreamScope::session(session, true)),
            )
        })
        .collect::<Vec<_>>();
    let sidebar = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: true,
        },
    );

    let matched = sessions.last().unwrap().0;
    publish(&st, 0, delta(matched));
    sessions.last().unwrap().1.wait_for(1).await;
    assert!(
        sessions[..999]
            .iter()
            .all(|(_, stream)| stream.count() == 0)
    );
    assert_eq!(sidebar.count(), 0);
    assert_eq!(st.stream_conversions.load(Ordering::Relaxed), 1);

    drop(sessions.pop());
    {
        let routes = st.frames.routes.read().unwrap();
        assert_eq!(routes.by_session.len(), 999);
        assert_eq!(routes.by_ancestor_interactions.len(), 999);
        assert!(!routes.by_session.contains_key(&matched));
        assert!(!routes.by_ancestor_interactions.contains_key(&matched));
    }

    // A durable root creation fences dispatch of the preceding frames for
    // this session. Neither the live delta nor durable ListEvent::Never
    // has an interested recipient after disconnect.
    publish(&st, 0, delta(matched));
    publish(&st, 1, delta(matched));
    publish(&st, 2, created(&st, matched, None));
    sidebar.wait_for(1).await;
    assert!(sessions.iter().all(|(_, stream)| stream.count() == 0));
    assert_eq!(st.stream_conversions.load(Ordering::Relaxed), 2);
    let frame = sidebar.next(false);
    assert!(matches!(
        &frame.frame.frame,
        Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq: 2,
            ..
        }))
    ));

    drop(sidebar);
    assert!(
        st.frames
            .routes
            .read()
            .unwrap()
            .global_list_and_interactions
            .is_empty()
    );
    app.shutdown().await;
}

#[tokio::test]
async fn routing_distinguishes_roots_own_sessions_ancestors_and_globals() {
    let app = state().await;
    let st = app.server_state();
    let root = SessionId::new();
    let middle = SessionId::new();
    let child = SessionId::new();
    for (session, parent) in [(root, None), (middle, Some(root)), (child, Some(middle))] {
        st.engine
            .store()
            .append_events(session, vec![created(&st, session, parent)])
            .await
            .unwrap();
    }
    let all = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: false,
        },
    );
    let sidebar = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: true,
        },
    );
    let root_only = Probe::new(&st.frames, StreamScope::session(root, false));
    let tree = Probe::new(&st.frames, StreamScope::session(root, true));
    let middle_tree = Probe::new(&st.frames, StreamScope::session(middle, true));
    let own = Probe::new(&st.frames, StreamScope::session(child, true));

    // A durable title change is visible in the sidebar only for a root.
    for (session, seq) in [(child, 2), (root, 3)] {
        publish(
            &st,
            seq,
            Event::SessionTitled {
                session,
                title: "renamed".into(),
            },
        );
    }

    sidebar.wait_for(1).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while all
            .subscription
            .subscriber
            .inbox
            .lock()
            .unwrap()
            .frames
            .entries
            .len()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(all.count(), 1);
    let child_frame = all.next(false);
    assert!(Arc::ptr_eq(&child_frame, &own.next(false)));
    let root_frame = all.next(false);
    assert!(Arc::ptr_eq(&root_frame, &sidebar.next(false)));
    assert!(Arc::ptr_eq(&root_frame, &root_only.next(false)));
    assert!(Arc::ptr_eq(&root_frame, &tree.next(false)));
    assert_eq!(middle_tree.count(), 0);
    assert_eq!(st.stream_conversions.load(Ordering::Relaxed), 2);

    // Descendant asks reach the child's own stream and every tree ancestor.
    // Probe one of each type so a tree subscription cannot receive twice.
    let events = [
        PendingEvent::QuestionRequested(crate::server::pending::QuestionRequestView {
            session: child,
            id: "question".into(),
            questions: vec![],
        }),
        PendingEvent::PermissionRequested(crate::server::pending::PermissionRequestView {
            session: Some(child),
            id: "permission".into(),
            action: "bash".into(),
            resource: "test".into(),
            always: vec![],
            message_id: None,
            call_id: None,
            tool: None,
            group: None,
        }),
        PendingEvent::Resolved {
            session: Some(child),
            id: "question".into(),
        },
    ];
    let (tree_tx, mut ancestry) = mpsc::channel(1);
    for (i, event) in events.into_iter().enumerate() {
        route_interaction(&st.frames, &tree_tx, 1, i as u64 + 1, event);
        ancestry.try_recv().unwrap().run(&st).await;
        let frame = all.next(true);
        for probe in [&sidebar, &tree, &middle_tree, &own] {
            assert!(Arc::ptr_eq(&frame, &probe.next(true)));
        }
    }
    assert_eq!(root_only.count(), 1);
    assert_eq!(all.count(), 4);
    assert_eq!(tree.count(), 4);
    assert_eq!(middle_tree.count(), 3);
    assert_eq!(own.count(), 4);

    // Process-wide notices are eligible for all four scopes. Project/list
    // notices use only the global buckets.
    st.frames
        .notice(3, 1, true, || catalog_updated_frame(&Value::Null));
    for probe in [&all, &sidebar, &root_only, &tree, &middle_tree, &own] {
        probe.next(true);
    }
    st.frames.notice(4, 1, false, projects_updated_frame);
    assert!(Arc::ptr_eq(&all.next(true), &sidebar.next(true)));
    assert_eq!(root_only.count(), 2);
    assert_eq!(middle_tree.count(), 4);

    drop(all);
    assert!(st.frames.routes.read().unwrap().global_all.is_empty());
    app.shutdown().await;
}

#[derive(Clone)]
pub(super) struct LookupGate {
    pub(super) session: SessionId,
    pub(super) entered: Arc<Notify>,
    pub(super) release: Arc<Notify>,
}

impl LookupGate {
    fn install(hub: &FrameHub, session: SessionId) -> Self {
        let gate = Self {
            session,
            entered: Arc::default(),
            release: Arc::default(),
        };
        *hub.lookup_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .unwrap();
    }
}

fn resolved(session: SessionId, id: &str) -> PendingEvent {
    PendingEvent::Resolved {
        session: Some(session),
        id: id.into(),
    }
}

fn title(session: SessionId) -> Event {
    Event::SessionTitled {
        session,
        title: "renamed".into(),
    }
}

#[tokio::test]
async fn blocked_ancestry_lookup_leaves_direct_notices_live_and_caches_parents() {
    let app = state().await;
    let st = app.server_state();
    let root = SessionId::new();
    let child = SessionId::new();
    let unrelated = SessionId::new();

    for (session, parent) in [(root, None), (child, Some(root))] {
        st.engine
            .store()
            .append_events(session, vec![created(&st, session, parent)])
            .await
            .unwrap();
    }
    let global = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: true,
        },
    );
    let own = Probe::new(&st.frames, StreamScope::session(child, false));
    let other = Probe::new(&st.frames, StreamScope::session(unrelated, false));
    let tree = Probe::new(&st.frames, StreamScope::session(root, true));
    let gate = LookupGate::install(&st.frames, child);

    st.permission_requests
        .publish_for_test(resolved(child, "first"));
    gate.wait().await;
    let first = own.next(true);
    assert!(Arc::ptr_eq(&first, &global.next(true)));
    assert_eq!(tree.count(), 0);

    st.permission_requests
        .publish_for_test(resolved(unrelated, "unrelated"));
    other.wait_for(1).await;
    assert!(Arc::ptr_eq(&other.next(true), &global.next(true)));
    st.catalog_updates
        .send(serde_json::json!({"properties": {"projectId": "during-lookup"}}))
        .unwrap();
    tree.wait_for(1).await;
    let catalog = tree.next(true);
    assert!(matches!(
        &catalog.frame.frame,
        Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            payload: Some(pb::stream_event::Payload::CatalogUpdated(_)),
            ..
        }))
    ));
    assert!(Arc::ptr_eq(&catalog, &global.next(true)));
    own.next(true);

    gate.release.notify_one();
    tree.wait_for(2).await;
    assert!(Arc::ptr_eq(&tree.next(true), &first));
    assert_eq!(st.frames.parent(child), Some(Some(root)));
    assert_eq!(st.frames.parent(root), Some(None));

    // Leave the lookup gate armed. The repeat can finish only on cache hits.
    st.permission_requests
        .publish_for_test(resolved(child, "second"));
    tree.wait_for(3).await;
    assert!(Arc::ptr_eq(&tree.next(true), &own.next(true)));
    app.shutdown().await;
}

#[tokio::test]
async fn blocked_root_lookup_and_sidebar_overflow_leave_session_workers_live() {
    let app = state().await;
    let st = app.server_state();
    let slow = SessionId::new();
    let other = std::iter::repeat_with(SessionId::new)
        .find(|id| {
            session_worker(&st.frames.worker_hash, Some(*id))
                != session_worker(&st.frames.worker_hash, Some(slow))
        })
        .unwrap();
    st.engine
        .store()
        .append_events(slow, vec![created(&st, slow, None)])
        .await
        .unwrap();
    let own = Probe::new(&st.frames, StreamScope::session(slow, false));
    let unrelated = Probe::new(&st.frames, StreamScope::session(other, false));
    let sidebar = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: true,
        },
    );
    let global = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: false,
        },
    );
    let gate = LookupGate::install(&st.frames, slow);

    publish(&st, 1, title(slow));
    gate.wait().await;
    own.next(false);
    global.wait_for(1).await;
    global.next(false);
    assert_eq!(sidebar.count(), 0);

    // Fill the sidebar's pending-job budget while the first lookup waits.
    // Each owning-session delivery keeps the engine input ring current.
    let overflow_seq = st.frames.capacity as u64 + 2;
    for seq in 2..=overflow_seq {
        publish(&st, seq, title(slow));
        own.wait_for(seq).await;
        own.next(false);
    }
    sidebar.wait_for(1).await;
    assert!(matches!(sidebar.pop(false), Some(Delivery::Resync)));

    publish(&st, 0, delta(other));
    unrelated.wait_for(1).await;
    unrelated.next(false);
    assert!(unrelated.pop(false).is_none());

    // A creation seeds the root cache without looking at the store.
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while st.frames.parent(slow).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    publish(&st, overflow_seq + 1, created(&st, other, None));
    publish(&st, overflow_seq + 2, title(other));
    sidebar.wait_for(2).await;
    for seq in [overflow_seq + 1, overflow_seq + 2] {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(Delivery::Frame(frame)) = sidebar.pop(false) {
                    assert!(matches!(&frame.frame.frame, Some(pb::stream_frame::Frame::Event(pb::StreamEvent { seq: got, .. })) if *got == seq));
                    break;
                }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
    }
    assert!(sidebar.pop(false).is_none());
    assert_eq!(st.frames.parent(other), Some(None));
    app.shutdown().await;
}

#[tokio::test]
async fn full_session_worker_marks_only_dropped_recipients_and_skips_stale_work() {
    let app = state().await;
    let st = app.server_state();
    let id = SessionId::new();
    let local = Probe::new(&st.frames, StreamScope::session(id, false));
    let unrelated = Probe::new(&st.frames, StreamScope::session(SessionId::new(), false));
    let sidebar = Probe::new(
        &st.frames,
        StreamScope::Global {
            interactions_only: true,
        },
    );
    let (worker, mut pending) = EngineLane::new(1);
    let work = |index| EngineWork {
        index,
        recipients: vec![local.subscription.subscriber.clone()],
        input: EngineInput::Frame(Arc::new(EngineFrame {
            envelope: Envelope {
                seq: EventSeq(0),
                ts_millis: 0,
                event: delta(id),
            },
            encoded: OnceLock::new(),
        })),
    };

    worker.submit(vec![work(1)], st.frames.capacity);
    worker.submit(vec![work(2)], st.frames.capacity);
    assert!(matches!(local.pop(false), Some(Delivery::Resync)));
    assert_eq!(unrelated.count(), 0);
    assert_eq!(sidebar.count(), 0);
    let batch = pending.try_recv().unwrap();
    drop(batch.reservation);
    batch.jobs.into_iter().next().unwrap().run(&st).await;
    assert!(local.pop(false).is_none());
    worker.submit(vec![work(3)], st.frames.capacity);
    let batch = pending.try_recv().unwrap();
    drop(batch.reservation);
    batch.jobs.into_iter().next().unwrap().run(&st).await;
    local.next(false);
    app.shutdown().await;
}

#[tokio::test]
async fn notice_source_lag_surfaces_resync_and_catalog_refresh_with_original_tails() {
    use crate::server::v2::events::frame_stream;
    use futures::StreamExt;

    let app = state().await;
    let st = app.server_state();
    let scope = StreamScope::Global {
        interactions_only: true,
    };
    let mut session = Box::pin(frame_stream(
        st.clone(),
        StreamScope::session(SessionId::new(), false),
        7,
        None,
    ));
    // Retained interactions belong to other sessions. This stream could
    // only receive a resync from the source's lag, not its own inbox.
    for _ in 0..=NOTICE_CAPACITY {
        st.permission_requests
            .publish_for_test(resolved(SessionId::new(), "overflow"));
    }
    let gap = tokio::time::timeout(Duration::from_secs(5), session.next())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&gap.frame.frame, Some(pb::stream_frame::Frame::Resync(gap)) if gap.last_seq == 7)
    );
    assert_eq!(app.gap_fill_requests(), 1);

    let mut early = Box::pin(frame_stream(st.clone(), scope, 0, None));
    // The current-thread runtime cannot drain the source before its ring
    // overflows and the late subscriber captures its source tail.
    for i in 0..=NOTICE_CAPACITY {
        st.catalog_updates
            .send(serde_json::json!({"properties": {"projectId": format!("project-{i}")}}))
            .unwrap();
    }
    let mut late = Box::pin(frame_stream(st.clone(), scope, 0, None));
    st.catalog_updates
        .send(serde_json::json!({"properties": {"projectId": "after-subscribe"}}))
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = early.next().await.unwrap();
            if let Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                payload: Some(pb::stream_event::Payload::CatalogUpdated(notice)),
                ..
            })) = &frame.frame.frame
                && notice.project_id.is_empty()
            {
                break;
            }
        }
        let frame = late.next().await.unwrap();
        assert!(
            matches!(&frame.frame.frame, Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            payload: Some(pb::stream_event::Payload::CatalogUpdated(notice)), ..
        })) if notice.project_id == "after-subscribe")
        );
        assert!(futures::poll!(late.next()).is_pending());
    })
    .await
    .unwrap();
    app.shutdown().await;
}

#[tokio::test]
async fn notice_source_resync_discards_an_ask_whose_resolution_was_lost() {
    let app = state().await;
    let st = app.server_state();
    let session = SessionId::new();
    let probe = Probe::new(&st.frames, StreamScope::session(session, false));

    st.permission_requests
        .publish_for_test(PendingEvent::PermissionRequested(
            crate::server::pending::PermissionRequestView {
                session: Some(session),
                id: "stale-ask".into(),
                action: "bash".into(),
                resource: "test".into(),
                always: vec![],
                message_id: None,
                call_id: None,
                tool: None,
                group: None,
            },
        ));
    probe.wait_for(1).await;

    // Leave the ask buffered. Lose its resolution in the source ring while
    // the retained notices belong to other sessions.
    st.permission_requests
        .publish_for_test(resolved(session, "stale-ask"));
    for _ in 0..NOTICE_CAPACITY {
        st.permission_requests
            .publish_for_test(resolved(SessionId::new(), "unrelated"));
    }
    st.permission_requests
        .publish_for_test(resolved(session, "after-gap"));

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let resolved = {
                let inbox = probe.subscription.subscriber.inbox.lock().unwrap();
                matches!(inbox.notices.entries.back(), Some(Delivery::Frame(frame))
                if matches!(&frame.frame.frame, Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                    payload: Some(pb::stream_event::Payload::InteractionResolved(resolution)), ..
                })) if resolution.request == "after-gap"))
            };
            if resolved {
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    assert!(matches!(probe.pop(true), Some(Delivery::Resync)));
    assert!(
        matches!(&probe.next(true).frame.frame, Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
        payload: Some(pb::stream_event::Payload::InteractionResolved(resolution)), ..
    })) if resolution.request == "after-gap")
    );
    assert!(probe.pop(true).is_none());
    app.shutdown().await;
}

#[test]
fn notice_inbox_overflow_discards_every_pre_resync_entry() {
    let session = SessionId::new();
    let mut inbox = Inbox::default();
    let notice = |id| Delivery::Frame(SharedFrame::new(interaction_frame(resolved(session, id))));
    for id in ["first", "second", "after-gap"] {
        assert!(inbox.push(&notice(id), Route::Notice, 2));
    }

    assert!(matches!(inbox.pop_notice(), Some(Delivery::Resync)));
    assert!(matches!(inbox.pop_notice(), Some(Delivery::Frame(frame))
        if matches!(&frame.frame.frame, Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            payload: Some(pb::stream_event::Payload::InteractionResolved(resolution)), ..
        })) if resolution.request == "after-gap")));
    assert!(inbox.pop_notice().is_none());
}
