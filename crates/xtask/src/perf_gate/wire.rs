//! Observe the real HTTP stream up to a durable fence after the measured turn.
use std::{net::SocketAddr, time::Duration};

use anyhow::{Context as _, ensure};
use eventsource_stream::Eventsource as _;
use futures::TryStreamExt as _;
use hya_proto::{Envelope, Event};
use serde_json::Value;

pub(super) async fn subscribe(
    state: hya_server::AppState,
    session: hya_proto::SessionId,
) -> anyhow::Result<(
    tokio::task::JoinHandle<std::io::Result<()>>,
    reqwest::Response,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            hya_server::router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(format!(
            "http://{address}/v2/sessions/{session}/events/stream"
        ))
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?;
    Ok((server, response))
}

pub(super) async fn count(
    response: reqwest::Response,
    fence: u64,
    log: &[Envelope],
) -> anyhow::Result<u64> {
    let mut expected_parts = Vec::new();
    let mut expected_tools = Vec::new();
    for envelope in log {
        match envelope.event {
            Event::TextStart { .. } | Event::ToolInputStart { .. } => {
                expected_parts.push(envelope.seq.0)
            }
            Event::ToolCallRequested { .. }
            | Event::ToolResult { .. }
            | Event::ToolPartUpdated { .. } => {
                expected_tools.push(envelope.seq.0);
            }
            _ => {}
        }
    }

    let mut frames = response.bytes_stream().eventsource();
    let mut live_frames = 0;
    let mut parts = Vec::new();
    let mut tools = Vec::new();
    loop {
        let frame = frames
            .try_next()
            .await?
            .context("SSE ended before the durable fence")?;
        let frame: Value = serde_json::from_str(&frame.data)?;
        ensure!(
            frame.get("resync").is_none(),
            "SSE fixture unexpectedly resynced"
        );
        let Some(event) = frame.get("event") else {
            continue;
        };
        // Protojson omits the live-only sequence sentinel.
        let seq: u64 = event["seq"].as_str().unwrap_or("0").parse()?;
        if seq == fence {
            break;
        }
        if seq == 0 && event.get("partAppended").is_some() {
            live_frames += 1;
        }
        if seq > 0 && event.get("partStarted").is_some() {
            parts.push(seq);
        }
        if seq > 0 && event.get("toolStateChanged").is_some() {
            tools.push(seq);
        }
    }
    parts.sort_unstable();
    tools.sort_unstable();
    ensure!(
        parts == expected_parts,
        "SSE lost or duplicated durable partStarted frames"
    );
    ensure!(
        tools == expected_tools,
        "SSE lost or duplicated durable toolStateChanged frames"
    );
    Ok(live_frames)
}
