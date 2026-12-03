//! Measure acknowledged event depth while an external writer holds SQLite.
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use hya_proto::{AgentName, Event, ModelRef, SessionId, SessionKind};
use hya_store::{ExitDrainReport, SessionStore};
use sqlx::{Connection as _, SqliteConnection, sqlite::SqliteConnectOptions};

pub(super) async fn depth(dir: &Path) -> anyhow::Result<u64> {
    let db = dir.join("queue.db");
    let path = db.to_str().context("queue fixture database path")?;
    let store = SessionStore::connect_with_write_timeout(path, Duration::from_millis(250)).await?;
    let session = SessionId::new();
    store
        .append_event(
            session,
            &Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new("hya-bare"),
                model: ModelRef::new("fake/model"),
                workdir: dir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            },
        )
        .await?;
    let mut external = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&db)
            .busy_timeout(Duration::from_secs(5)),
    )
    .await?;
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut external)
        .await?;
    let mut acknowledged = Vec::new();
    for index in 0..32 {
        acknowledged.extend(
            store
                .append_events(
                    session,
                    vec![Event::SessionTitled {
                        session,
                        title: format!("queued {index}"),
                    }],
                )
                .await?,
        );
    }
    let report = store.drain_for_exit(Duration::ZERO).await;
    sqlx::query("COMMIT").execute(&mut external).await?;
    let ExitDrainReport::Unpersisted { events, .. } = report else {
        anyhow::bail!("expected a stalled writer with queued events, got {report:?}");
    };
    ensure!(
        matches!(
            store.drain_for_exit(Duration::from_secs(5)).await,
            ExitDrainReport::Recovered { .. }
        ),
        "writer did not recover and drain"
    );
    let persisted = store.replay(session).await?;
    ensure!(
        persisted.get(1..) == Some(acknowledged.as_slice()),
        "writer recovery changed acknowledged replay"
    );
    Ok(events)
}
