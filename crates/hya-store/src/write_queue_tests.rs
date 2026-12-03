use super::*;
use crate::SessionStore;
use futures::poll;
use sqlx::Connection as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

struct Db(
    PathBuf,
    #[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>,
);

impl Db {
    async fn open(timeout: Duration) -> (Self, SessionStore, SqliteConnection) {
        let guard = crate::file_store_test_lock().await;
        let dir = Self(
            std::env::temp_dir().join(format!("hya-queue-{}", SessionId::new())),
            guard,
        );
        std::fs::create_dir(&dir.0).unwrap();
        let path = dir.0.join("test.db");
        let config = WriteQueueConfig {
            max_queue_ops: NonZeroU16::new(2).unwrap(),
            max_queue_bytes: NonZeroU32::new(1024).unwrap(),
        };
        let store =
            SessionStore::connect_configured(path.to_str().unwrap(), timeout, READ_TIMEOUT, config)
                .await
                .unwrap();
        let external = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path))
            .await
            .unwrap();
        (dir, store, external)
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn title(session: SessionId, title: String) -> Vec<Event> {
    vec![Event::SessionTitled { session, title }]
}

async fn lock(external: &mut SqliteConnection) {
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(external)
        .await
        .unwrap();
}

async fn unlock(external: &mut SqliteConnection) {
    sqlx::query("COMMIT").execute(external).await.unwrap();
}

#[tokio::test]
async fn cancellation_and_interactive_priority_preserve_budget_and_sequence() {
    let (_db, store, mut external) = Db::open(WRITE_TIMEOUT).await;
    lock(&mut external).await;
    let session = SessionId::new();
    let inner = &store.write_queue.as_ref().unwrap().0.0;

    let mut head = Box::pin(store.append_events(session, title(session, "x".repeat(600))));
    assert!(poll!(&mut head).is_pending());
    tokio::time::timeout(WRITE_TIMEOUT, async {
        while inner.state().queue.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(head); // It still owns its permits and must commit.

    let mut byte_waiter = Box::pin(store.append_events(session, title(session, "y".repeat(600))));
    assert!(poll!(&mut byte_waiter).is_pending());
    assert_eq!(store.write_queue_metrics().unwrap().depth, 1);
    assert_eq!(inner.bulk_budget.ops.available_permits(), 0);
    drop(byte_waiter);
    assert_eq!(inner.bulk_budget.ops.available_permits(), 1);

    let mut bulk = Box::pin(store.append_events(session, title(session, "bulk".into())));
    assert!(poll!(&mut bulk).is_pending());
    let mut cancelled = Box::pin(store.append_events(session, title(session, "cancelled".into())));
    assert!(poll!(&mut cancelled).is_pending());
    drop(cancelled);

    let mut raw = Box::pin(store.begin_transaction());
    assert!(poll!(&mut raw).is_pending());

    let mut interactive: Vec<_> = (0..INTERACTIVE_OPS)
        .map(|_| {
            Box::pin(store.append_interactive_event(
                session,
                Event::SessionPermissionModeSet {
                    session,
                    mode: "default".into(),
                },
            ))
        })
        .collect();
    for request in &mut interactive {
        assert!(poll!(request).is_pending());
    }
    let metrics = store.write_queue_metrics().unwrap();
    assert_eq!(metrics.depth, 2 + INTERACTIVE_OPS);
    assert_eq!(metrics.charged_bytes, metrics.queued_bytes);
    assert!(!metrics.degraded);
    assert!(store.replay(session).await.unwrap().is_empty());

    unlock(&mut external).await;
    for (i, request) in interactive.into_iter().enumerate() {
        let envs = request.await.unwrap();
        assert_eq!(envs[0].seq, EventSeq(2 + i as u64));
        assert!(
            store
                .replay(session)
                .await
                .unwrap()
                .iter()
                .any(|stored| stored.seq == envs[0].seq)
        );
    }
    assert_eq!(bulk.await.unwrap()[0].seq, EventSeq(6));
    raw.await.unwrap().rollback().await.unwrap();
    let replay = store.replay(session).await.unwrap();
    assert_eq!(
        replay.iter().map(|env| env.seq.0).collect::<Vec<_>>(),
        (1..=6).collect::<Vec<_>>()
    );
    assert_eq!(inner.bulk_budget.ops.available_permits(), 2);
    assert_eq!(inner.bulk_budget.bytes.available_permits(), 1024);
    assert_eq!(
        inner.interactive_budget.ops.available_permits(),
        INTERACTIVE_OPS
    );
    assert_eq!(
        inner.interactive_budget.bytes.available_permits(),
        INTERACTIVE_BYTES as usize
    );
    assert_eq!(
        store.drain_for_exit(Duration::ZERO).await,
        ExitDrainReport::Clean
    );
}

#[tokio::test]
async fn stalled_head_keeps_oversized_write_exclusive_to_its_byte_budget() {
    let timeout = Duration::from_millis(100);
    let (_db, store, mut external) = Db::open(timeout).await;
    lock(&mut external).await;
    let session = SessionId::new();
    let content = vec![b'x'; 2048];
    tokio::time::timeout(
        Duration::from_secs(5),
        store.put_file_blob(session, "blob", &content),
    )
    .await
    .unwrap()
    .unwrap();

    let metrics = store.write_queue_metrics().unwrap();
    assert!(metrics.degraded);
    assert_eq!(metrics.depth, 1);
    assert_eq!(metrics.queued_bytes, content.len());
    assert_eq!(metrics.charged_bytes, 1024);
    let mut tail = Box::pin(store.append_events(session, title(session, "tail".into())));
    assert!(poll!(&mut tail).is_pending());
    assert_eq!(store.write_queue_metrics().unwrap(), metrics);
    assert!(matches!(
        store.begin_transaction().await,
        Err(StoreError::StoreDegraded { .. })
    ));

    unlock(&mut external).await;
    assert_eq!(tail.await.unwrap()[0].seq, EventSeq(1));
    assert!(matches!(
        store.drain_for_exit(Duration::ZERO).await,
        ExitDrainReport::Recovered { .. }
    ));
    assert_eq!(
        store.file_blob(session, "blob").await.unwrap(),
        Some(content)
    );
    assert_eq!(store.health(), StoreHealth::Healthy);
}

// Step real SQLite event inserts one at a time without relying on disk speed.
async fn gate_writes(
    store: &SessionStore,
) -> (
    tokio::sync::mpsc::UnboundedReceiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (started_tx, started_rx) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let mut conn = store.writer_pool.acquire().await.unwrap();
    conn.lock_handle()
        .await
        .unwrap()
        .create_collation("test_write_gate", move |left, right| {
            let _ = started_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv();
            left.cmp(right)
        })
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER test_write_gate BEFORE INSERT ON event_log
         BEGIN SELECT NEW.payload = 'gate' COLLATE test_write_gate; END",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);

    (started_rx, release_tx)
}

#[tokio::test]
async fn steady_head_progress_can_outlast_the_write_timeout() {
    let timeout = Duration::from_secs(60);
    let (_db, store, mut viewer) = Db::open(timeout).await;
    let (mut started_rx, release_tx) = gate_writes(&store).await;

    let session = SessionId::new();
    let mut first = Box::pin(store.append_events(session, title(session, "first".into())));
    let mut second = Box::pin(store.append_events(session, title(session, "second".into())));
    assert!(poll!(&mut first).is_pending());
    assert!(poll!(&mut second).is_pending());
    let mut barrier = Box::pin(store.begin_transaction());
    assert!(poll!(&mut barrier).is_pending());

    // Advance virtual time while each actual SQLite transaction is in flight.
    // Each head gets 40s; the tail and raw barrier see 80s from submission.
    for expected in [0_i64, 1] {
        tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let committed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM event_log")
            .fetch_one(&mut viewer)
            .await
            .unwrap();
        assert_eq!(committed, expected);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(40)).await;
        tokio::time::resume();
        assert_eq!(store.health(), StoreHealth::Healthy);
        assert!(poll!(&mut second).is_pending());
        assert!(poll!(&mut barrier).is_pending());
        release_tx.send(()).unwrap();
    }

    assert_eq!(first.await.unwrap()[0].seq, EventSeq(1));
    assert_eq!(second.await.unwrap()[0].seq, EventSeq(2));
    barrier.await.unwrap().rollback().await.unwrap();
    assert_eq!(
        store.drain_for_exit(Duration::ZERO).await,
        ExitDrainReport::Clean
    );
}

#[tokio::test]
async fn waiting_interactive_write_runs_between_raw_transactions() {
    let (_db, store, _) = Db::open(WRITE_TIMEOUT).await;
    let active = store.begin_transaction().await.unwrap();
    let mut raw = Box::pin(store.begin_transaction());
    assert!(poll!(&mut raw).is_pending());
    let session = SessionId::new();
    let mut interactive = Box::pin(
        store.append_interactive_event(session, title(session, "interactive".into()).remove(0)),
    );
    assert!(poll!(&mut interactive).is_pending());
    assert_eq!(store.write_queue_metrics().unwrap().depth, 1);
    active.rollback().await.unwrap();

    let (envelopes, next_raw) =
        tokio::time::timeout(WRITE_TIMEOUT, async { tokio::join!(interactive, raw) })
            .await
            .unwrap();
    let mut next_raw = next_raw.unwrap();
    let seq: i64 = sqlx::query_scalar("SELECT seq FROM event_log")
        .fetch_one(&mut *next_raw)
        .await
        .unwrap();
    assert_eq!(envelopes.unwrap()[0].seq.0, seq as u64);
    next_raw.rollback().await.unwrap();
}

#[tokio::test]
async fn raw_begin_times_out_on_external_lock_and_releases_writer() {
    let (_db, store, mut external) = Db::open(Duration::from_millis(100)).await;
    lock(&mut external).await;
    let result = tokio::time::timeout(Duration::from_secs(3), store.begin_transaction())
        .await
        .expect("raw acquisition exceeded its write timeout");
    assert!(result.unwrap_err().is_storage_fault());

    let session = SessionId::new();
    let queued = tokio::time::timeout(
        Duration::from_secs(3),
        store.append_events(session, title(session, "while locked".into())),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(store.health(), StoreHealth::Degraded { .. }));
    assert_eq!(queued[0].seq, EventSeq(1));
    unlock(&mut external).await;
    assert!(matches!(
        store.drain_for_exit(Duration::from_secs(3)).await,
        ExitDrainReport::Recovered { .. }
    ));
    store
        .begin_transaction()
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
}

#[tokio::test]
async fn successful_head_restores_commit_acks_before_the_queue_empties() {
    let (_db, store, _) = Db::open(WRITE_TIMEOUT).await;
    let (mut started, release) = gate_writes(&store).await;
    let session = SessionId::new();
    let mut first = Box::pin(store.append_events(session, title(session, "head".into())));
    assert!(poll!(&mut first).is_pending());
    started.recv().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(WRITE_TIMEOUT + Duration::from_millis(1)).await;
    tokio::time::resume();
    first.await.unwrap();
    let old_tail = store
        .append_events(session, title(session, "acknowledged".into()))
        .await
        .unwrap();

    release.send(()).unwrap();
    started.recv().await.unwrap();
    let mut new_tail =
        Box::pin(store.append_events(session, title(session, "post-recovery".into())));
    assert!(poll!(&mut new_tail).is_pending());
    assert_eq!(store.write_queue_metrics().unwrap().depth, 2);

    release.send(()).unwrap();
    started.recv().await.unwrap();
    assert_eq!(store.health(), StoreHealth::Healthy);
    assert_eq!(store.write_queue_metrics().unwrap().depth, 1);
    assert!(poll!(&mut new_tail).is_pending());
    release.send(()).unwrap();
    assert_eq!(new_tail.await.unwrap()[0].seq.0, old_tail[0].seq.0 + 1);
}

#[cfg(unix)]
#[tokio::test]
async fn permanent_halt_releases_raw_and_both_lanes_admission_waiters() {
    let (db, store, _) = Db::open(WRITE_TIMEOUT).await;
    let active = store.begin_transaction().await.unwrap();
    let mut raw = Box::pin(store.begin_transaction());
    assert!(poll!(&mut raw).is_pending());
    let session = SessionId::new();
    let mut bulk: Vec<_> = (0..3)
        .map(|_| Box::pin(store.append_events(session, title(session, "x".repeat(1024)))))
        .collect();
    for request in &mut bulk {
        assert!(poll!(request).is_pending());
    }
    let mut interactive: Vec<_> = (0..=INTERACTIVE_OPS)
        .map(|_| {
            Box::pin(store.append_interactive_event(
                session,
                Event::SessionPermissionModeSet {
                    session,
                    mode: "default".into(),
                },
            ))
        })
        .collect();
    for request in &mut interactive {
        assert!(poll!(request).is_pending());
    }
    assert_eq!(store.write_queue_metrics().unwrap().depth, INTERACTIVE_OPS);
    std::fs::rename(db.0.join("test.db"), db.0.join("moved.db")).unwrap();
    let queue = store.write_queue.as_ref().unwrap();
    assert!(queue.check_disk_readable().is_err());

    tokio::time::timeout(WRITE_TIMEOUT, async {
        let results = futures::future::join(
            futures::future::join_all(bulk),
            futures::future::join_all(interactive),
        ).await;
        for result in results.0.into_iter().chain(results.1) {
            assert!(matches!(result, Err(StoreError::StoreDegraded { reason }) if reason.contains("missing")));
        }
        assert!(matches!(raw.await, Err(StoreError::StoreDegraded { .. })));
    }).await.unwrap();
    active.rollback().await.unwrap();
    assert!(matches!(
        store
            .append_events(session, title(session, "after halt".into()))
            .await,
        Err(StoreError::StoreDegraded { .. })
    ));
}
