//! Follow session-level updates between prompts and keep the daemon's tab watch alive.
use agent_client_protocol::{Result, v1::schema as acp};
use futures::StreamExt;
use hya_api::sdk::{Sdk, SdkError};
use hya_api::v2 as pb;
use std::{
    sync::{Weak, atomic::Ordering},
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{Editor, Session, admit::Live, lock, session::missing, turn::Wants, updates};

impl Session {
    pub(super) fn watermark(&self) -> u64 {
        self.seen_seq.load(Ordering::Relaxed)
    }

    pub(super) fn send(&self, client: &Editor, update: acp::SessionUpdate) -> Result<()> {
        client.send_notification(acp::SessionNotification::new(self.id.clone(), update))
    }

    /// The prompt and tab streams share a cursor so durable notifications are sent once.
    pub(super) fn publish_event(&self, client: &Editor, event: &pb::StreamEvent) -> Result<()> {
        use pb::stream_event::Payload as P;
        if event.seq != 0 && event.seq <= self.watermark() {
            return Ok(());
        }
        if event.session.is_empty() || event.session == self.id {
            match &event.payload {
                Some(P::SessionUpdated(update)) => {
                    self.publish_config(client, update, event.seq)?
                }
                Some(P::TodoUpdated(todo)) => self.send(client, updates::plan(&todo.items))?,
                _ => {}
            }
        }
        self.seen_seq.fetch_max(event.seq, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn publish_stopping(
        &self,
        client: &Editor,
        wants: Wants,
        stopping: &pb::ServerStopping,
    ) -> Result<()> {
        // The daemon sends this transient notice on both SSE connections.
        if wants.notices && !self.stopping_notified.swap(true, Ordering::Relaxed) {
            self.send(
                client,
                acp::SessionUpdate::Notice(
                    acp::Notice::new(acp::NoticeSeverity::Warning, "The hya daemon is stopping")
                        .description(stopping.reason.clone()),
                ),
            )?;
        }
        Ok(())
    }

    fn publish_config(&self, client: &Editor, update: &pb::SessionUpdated, seq: u64) -> Result<()> {
        if let Some(title) = &update.title {
            self.send(
                client,
                acp::SessionUpdate::SessionInfoUpdate(
                    acp::SessionInfoUpdate::new().title(title.clone()),
                ),
            )?;
        }
        if update.permission_mode.is_none() && update.model.is_none() {
            return Ok(());
        }
        let mut config = lock(&self.config);
        config.follow_update(update);
        self.seen_seq.fetch_max(seq, Ordering::Relaxed);
        if let Some(mode) = &update.permission_mode {
            self.send(
                client,
                acp::SessionUpdate::CurrentModeUpdate(acp::CurrentModeUpdate::new(mode.clone())),
            )?;
        }
        self.send(
            client,
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(config.options())),
        )
    }
}

pub(super) async fn run(
    session: Weak<Session>,
    stream: Live<'static>,
    client: Editor,
    wants: Wants,
    stop: CancellationToken,
    ready: oneshot::Receiver<()>,
) {
    tokio::select! {
        () = stop.cancelled() => {}
        _ = async {
            if ready.await.is_ok() {
                follow(&session, stream, &client, wants).await
            } else {
                Ok(())
            }
        } => {}
    }
}

async fn follow(
    session: &Weak<Session>,
    stream: Live<'static>,
    client: &Editor,
    wants: Wants,
) -> Result<()> {
    let Some(tab) = session.upgrade() else {
        return Ok(());
    };
    let (sdk, id) = (tab.sdk.clone(), tab.id.clone());
    drop(tab);
    let mut live = Some(stream);
    let mut refreshed: Option<pb::SessionInfo> = None;
    loop {
        if let Some(mut stream) = live.take()
            && catch_up(session, &sdk, &id, client).await?
        {
            if let Some(info) = refreshed.take() {
                when_idle(session, |tab| {
                    let mut config = lock(&tab.config);
                    if info.last_seq >= tab.watermark() {
                        config.follow(&info);
                    }
                })
                .await;
            }
            while let Some(Ok(pb::StreamFrame {
                frame: Some(pb::stream_frame::Frame::Event(event)),
            })) = stream.next().await
            {
                if let Some(pb::stream_event::Payload::ServerStopping(stopping)) = &event.payload {
                    if let Some(tab) = session.upgrade() {
                        tab.publish_stopping(client, wants, stopping)?;
                    }
                } else {
                    deliver(session, client, &event).await?;
                }
            }
        }
        // EOF, transport error or resync. Keep the last delivered sequence, since
        // the refreshed head may include durable events we have yet to publish.
        tokio::time::sleep(Duration::from_millis(250)).await;
        refreshed = match sdk.get_session(&id).await {
            Ok(info) => Some(info),
            Err(SdkError::Api { code, .. }) if missing(&code) => return Ok(()),
            Err(_) => continue,
        };
        let Some(since) = session.upgrade().map(|tab| tab.watermark()) else {
            return Ok(());
        };
        live = sdk.stream_session(&id, since).await.ok();
        if live.is_some()
            && let Some(tab) = session.upgrade()
        {
            tab.stopping_notified.store(false, Ordering::Relaxed);
        }
    }
}

/// The SSE endpoint only sends live frames. Read the gap after subscribing so
/// events produced while attaching, replaying the transcript, or offline survive.
async fn catch_up(session: &Weak<Session>, sdk: &Sdk, id: &str, client: &Editor) -> Result<bool> {
    let Some(mut since) = session.upgrade().map(|tab| tab.watermark()) else {
        return Ok(false);
    };
    loop {
        let Ok(page) = sdk.list_events(id, since).await else {
            return Ok(false);
        };
        if page.next_seq <= since {
            return Ok(true);
        }
        for event in page.events {
            deliver(session, client, &event).await?;
        }
        since = page.next_seq;
        when_idle(session, |tab| {
            tab.seen_seq.fetch_max(since, Ordering::Relaxed)
        })
        .await;
    }
}

async fn deliver(session: &Weak<Session>, client: &Editor, event: &pb::StreamEvent) -> Result<()> {
    when_idle(session, |tab| tab.publish_event(client, event))
        .await
        .unwrap_or(Ok(()))
}

/// A prompt owns event delivery while active. Retain the frame until it ends,
/// then skip anything already delivered using the shared cursor.
async fn when_idle<T>(session: &Weak<Session>, apply: impl FnOnce(&Session) -> T) -> Option<T> {
    loop {
        let idle = {
            let tab = session.upgrade()?;
            let active = lock(&tab.active);
            if active.is_none() {
                return Some(apply(&tab));
            }
            tab.idle.clone().notified_owned()
        };
        idle.await;
    }
}
