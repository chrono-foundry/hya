use std::path::Path;

use anyhow::{Context as _, ensure};
use futures::TryStreamExt as _;
use reqwest::Client;
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use sqlx::{Connection as _, SqliteConnection, sqlite::SqliteConnectOptions};

use super::{backend::Backend, request_json};

#[derive(Serialize)]
pub(super) struct Recovery {
    pub(super) active_provider_streams: usize,
    pub(super) committed_events: u64,
    pub(super) committed_watermark: i64,
    pub(super) committed_prefix_sha256: String,
    pub(super) session_replay_events: u64,
    pub(super) lost_committed_events: u64,
}

#[derive(PartialEq, Eq)]
struct Prefix {
    watermark: i64,
    rows: u64,
    digest: String,
}

async fn snapshot(db: &Path, through: i64) -> anyhow::Result<Prefix> {
    let mut conn =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(db).read_only(true))
            .await?;
    let mut rows = sqlx::query_as::<_, (i64, Vec<u8>, String, i64)>(
        "SELECT seq, session_id, payload, ts FROM event_log WHERE seq <= ? ORDER BY seq",
    )
    .bind(through)
    .fetch(&mut conn);
    let (mut total, mut watermark, mut digest) = (0, 0, Sha256::new());
    while let Some((seq, session, payload, time)) = rows.try_next().await? {
        digest.update(seq.to_le_bytes());
        digest.update(time.to_le_bytes());
        digest.update((session.len() as u64).to_le_bytes());
        digest.update(session);
        digest.update((payload.len() as u64).to_le_bytes());
        digest.update(payload);
        watermark = seq;
        total += 1;
    }
    Ok(Prefix {
        watermark,
        rows: total,
        digest: format!("{:x}", digest.finalize()),
    })
}

pub(super) async fn recover(
    backend: &mut Backend,
    client: &Client,
    session: &str,
    active_provider_streams: usize,
) -> anyhow::Result<Recovery> {
    ensure!(
        active_provider_streams > 0,
        "no in-flight provider work at crash"
    );
    backend.stop_for_snapshot().await?;
    let committed = snapshot(&backend.db, i64::MAX)
        .await
        .context("snapshot frozen backend")?;
    ensure!(committed.rows > 0, "no committed events at crash");
    let base = backend.restart_after_kill().await?;
    let replayed = snapshot(&backend.db, committed.watermark)
        .await
        .context("read durable prefix after restart")?;
    ensure!(
        replayed == committed,
        "committed prefix changed across SIGKILL (before {} rows, after {} rows)",
        committed.rows,
        replayed.rows
    );

    let url = format!("{base}/v2/sessions/{session}/events");
    let (mut since, mut session_replay_events) = (0, 0);
    loop {
        let page = request_json(client.get(&url).query(&[
            ("includeRaw", "true".to_owned()),
            ("sinceSeq", since.to_string()),
            ("limit", "128".to_owned()),
        ]))
        .await
        .context("replay committed events over the restarted backend")?;
        let raw = page["rawEnvelopes"]
            .as_array()
            .context("missing replay envelopes")?;
        for line in raw {
            let envelope: serde_json::Value =
                serde_json::from_str(line.as_str().context("invalid replay envelope")?)?;
            let seq = envelope["seq"]
                .as_i64()
                .context("missing replay sequence")?;
            ensure!(seq > since, "replay is out of order");
            since = seq;
            if seq <= committed.watermark {
                session_replay_events += 1;
            }
        }
        if raw.len() < 128 || since >= committed.watermark {
            break;
        }
    }
    ensure!(
        session_replay_events > 0,
        "no pre-crash session events replayed"
    );
    Ok(Recovery {
        active_provider_streams,
        committed_events: committed.rows,
        committed_watermark: committed.watermark,
        committed_prefix_sha256: committed.digest,
        session_replay_events,
        lost_committed_events: 0,
    })
}
