//! Project one admitted user turn into ordered editor updates. The v1 mirror
//! reconciles live deltas with their durable replacements.
use agent_client_protocol::{Result, v1::schema as acp};
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{BoxStream, FuturesUnordered},
};
use hya_api::v2 as pb;
use hya_sdk::SessionMirror;
use std::{collections::HashSet, time::Duration};
use tokio_util::sync::CancellationToken;

use super::{Editor, Session, admit, api, ask, lock, updates};

/// What the editor declared it can take beyond the base protocol.
#[derive(Clone, Copy, Default)]
pub(super) struct Wants {
    /// Questions as form elicitations.
    elicitation: bool,
    /// `compaction_update`s.
    compaction: bool,
    /// `notice`s.
    notices: bool,
}

impl Wants {
    pub(super) fn of(client: &acp::ClientCapabilities) -> Self {
        Self {
            elicitation: client
                .elicitation
                .as_ref()
                .is_some_and(|e| e.form.is_some()),
            compaction: client
                .session
                .as_ref()
                .is_some_and(|s| s.compaction.is_some()),
            notices: client.session.as_ref().is_some_and(|s| s.notices.is_some()),
        }
    }
}

pub(super) async fn run(
    session: &Session,
    client: Editor,
    kind: pb::create_turn_request::Kind,
    wants: Wants,
    cancel: &CancellationToken,
) -> Result<acp::StopReason> {
    let watermark = session
        .sdk
        .get_session(&session.id)
        .await
        .map_err(api)?
        .last_seq;
    let mut live = session
        .sdk
        .stream_session(&session.id, watermark)
        .await
        .map_err(api)?;
    let Some(turn) = admit::admit(
        &session.sdk,
        &session.id,
        &mut live,
        watermark,
        &kind,
        cancel,
        &admit::BUSY_BACKOFF_MS,
        Duration::from_secs(1),
    )
    .await?
    else {
        return Ok(acp::StopReason::Cancelled);
    };
    let mut output = Output {
        session,
        client,
        turn: turn.id.clone(),
        mirror: SessionMirror::from_messages(Vec::new(), watermark),
        within: false,
        updates: updates::Updates::new(session.workdir.clone()),
        wants,
        answered: HashSet::new(),
        replies: FuturesUnordered::new(),
        tree: crate::routed::Asks::new(session.id.clone()),
    };
    let result = output.drive(live, cancel).await;
    if result.is_err() {
        let _ = session
            .sdk
            .cancel_matching_turn(&session.id, &turn.id)
            .await;
    }
    result
}

struct Output<'a> {
    session: &'a Session,
    client: Editor,
    turn: String,
    within: bool,
    mirror: SessionMirror,
    updates: updates::Updates,
    wants: Wants,
    answered: HashSet<String>,
    replies: FuturesUnordered<BoxFuture<'a, Result<()>>>,
    tree: crate::routed::Asks,
}

impl Output<'_> {
    async fn drive(
        &mut self,
        mut live: BoxStream<'_, std::result::Result<pb::StreamFrame, hya_sdk::SdkError>>,
        cancel: &CancellationToken,
    ) -> Result<acp::StopReason> {
        let sdk = &self.session.sdk;
        let session = self.session.id.clone();
        let turn = self.turn.clone();
        let mut cancelling = false;
        loop {
            let wait = sdk.wait_turn(&session, &turn, Duration::from_millis(350));
            tokio::pin!(wait);
            let mut reconnect = false;
            let info = loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled(), if !cancelling => {
                        cancelling = true;
                        sdk.cancel_matching_turn(&session, &turn).await.map_err(api)?;
                    }
                    Some(reply) = self.replies.next(), if !self.replies.is_empty() => reply?,
                    info = &mut wait => break info.map_err(api)?,
                    frame = live.next(), if !reconnect => match frame {
                        Some(Ok(pb::StreamFrame { frame:Some(pb::stream_frame::Frame::Event(event)) })) => self.event(event)?,
                        Some(Ok(_)) => { self.lost_live(); self.replay().await?; }
                        _ => { self.lost_live(); reconnect = true; }
                    }
                }
            };
            if let Ok(pb::TurnState::Finished | pb::TurnState::Cancelled | pb::TurnState::Failed) =
                pb::TurnState::try_from(info.state)
            {
                self.replay().await?;
                if cancelling
                    || cancel.is_cancelled()
                    || info.state == pb::TurnState::Cancelled as i32
                {
                    return Ok(acp::StopReason::Cancelled);
                }
                if info.state == pb::TurnState::Failed as i32 {
                    return Err(super::turn_error(info.error_code, info.error_message));
                }
                return Ok(if info.finish == pb::FinishReason::Length as i32 {
                    acp::StopReason::MaxTokens
                } else {
                    acp::StopReason::EndTurn
                });
            }
            if reconnect {
                live = sdk
                    .stream_session(&session, self.mirror.last_seq)
                    .await
                    .map_err(api)?;
                self.replay().await?;
            }
            if self.within && !cancelling {
                for ask in sdk.list_interactions().await.map_err(api)? {
                    if self.tree.belongs(sdk, &ask.session).await {
                        self.ask(ask);
                    }
                }
            }
        }
    }

    fn lost_live(&mut self) {
        self.mirror.apply(&pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Resync(pb::ResyncFrame {
                last_seq: self.mirror.last_seq,
            })),
        });
    }
    async fn replay(&mut self) -> Result<()> {
        let mut since = self.mirror.last_seq;
        loop {
            let page = self
                .session
                .sdk
                .list_events(&self.session.id, since)
                .await
                .map_err(api)?;
            if page.next_seq <= since {
                break;
            }
            since = page.next_seq;
            for event in page.events {
                self.event(event)?;
            }
            self.mirror.last_seq = since;
        }
        Ok(())
    }

    fn event(&mut self, event: pb::StreamEvent) -> Result<()> {
        use pb::stream_event::Payload as P;
        if event.seq != 0 && event.seq <= self.mirror.last_seq {
            return Ok(());
        }
        match &event.payload {
            // Resident wakes append user messages inside this turn; WaitTurn
            // reports where it ends.
            Some(P::MessageStarted(m)) if m.message == self.turn => self.within = true,
            Some(P::PermissionRequested(p)) if self.within => {
                if let Some(ask) = &p.interaction {
                    self.ask(ask.clone());
                }
            }
            Some(P::QuestionRequested(q)) if self.within => {
                if let Some(ask) = &q.interaction {
                    self.ask(ask.clone());
                }
            }
            _ => {}
        }
        let own = event.session.is_empty() || event.session == self.session.id;
        // The daemon's last frame on every stream: the turn ends with an error next.
        if let Some(P::ServerStopping(stopping)) = &event.payload
            && self.wants.notices
        {
            self.send(acp::SessionUpdate::Notice(
                acp::Notice::new(acp::NoticeSeverity::Warning, "The hya daemon is stopping")
                    .description(stopping.reason.clone()),
            ))?;
        }
        if let Some(P::SessionUpdated(update)) = &event.payload
            && own
        {
            self.session_updated(update)?;
        }
        if !self.within {
            self.mirror.last_seq = self.mirror.last_seq.max(event.seq);
            return Ok(());
        }
        match &event.payload {
            Some(P::TodoUpdated(todo)) if own => self.send(updates::plan(&todo.items))?,
            // Title and summarizer side calls name no message and say nothing about the context.
            Some(P::TokensRecorded(tokens)) if own && !tokens.message.is_empty() => {
                let size = lock(&self.session.config).context_limit();
                if let Some(usage) = tokens.usage.as_ref().filter(|_| size > 0) {
                    let used = usage.input + usage.cache_read + usage.cache_write + usage.output;
                    self.send(acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(
                        used, size,
                    )))?;
                }
            }
            _ => {}
        }
        let frame = pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(event)),
        };
        self.mirror.apply(&frame);
        let Some(pb::stream_frame::Frame::Event(event)) = &frame.frame else {
            return Ok(());
        };
        if let Some(P::CompactionApplied(compaction)) = &event.payload
            && own
            && self.wants.compaction
        {
            self.send(self.compacted(compaction, event.seq))?;
        }
        let message_id = match &event.payload {
            Some(P::PartStarted(p)) => &p.message,
            Some(P::PartAppended(p)) => &p.message,
            Some(P::PartReplaced(p)) => &p.message,
            Some(P::PartsAdded(p)) => &p.message,
            Some(P::ToolStateChanged(p)) => &p.message,
            _ => return Ok(()),
        };
        // The editor shows its own prompt; resident wakes' user messages stay hidden.
        if let Some(message) = self.mirror.message(message_id)
            && message.role == pb::Role::Assistant as i32
        {
            for update in self.updates.message(message) {
                self.send(update)?;
            }
        }
        Ok(())
    }

    /// A finished compaction, with the summary its divider message carries.
    fn compacted(&self, compaction: &pb::CompactionApplied, seq: u64) -> acp::SessionUpdate {
        let summary: String = self
            .mirror
            .message(&compaction.message)
            .into_iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match &part.kind {
                Some(pb::part_info::Kind::Text(text)) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        let id = if compaction.message.is_empty() {
            seq.to_string()
        } else {
            compaction.message.clone()
        };
        let mut update = acp::CompactionUpdate::new(id, acp::CompactionStatus::Completed);
        if !summary.is_empty() {
            update = update.summary(vec![summary.into()]);
        }
        acp::SessionUpdate::CompactionUpdate(update)
    }

    fn send(&self, update: acp::SessionUpdate) -> Result<()> {
        self.client.send_notification(acp::SessionNotification::new(
            self.session.id.clone(),
            update,
        ))
    }

    /// Follow a title, mode, or model change, whoever made it.
    fn session_updated(&self, update: &pb::SessionUpdated) -> Result<()> {
        if let Some(title) = &update.title {
            self.send(acp::SessionUpdate::SessionInfoUpdate(
                acp::SessionInfoUpdate::new().title(title.clone()),
            ))?;
        }
        if update.permission_mode.is_none() && update.model.is_none() {
            return Ok(());
        }
        let mut config = lock(&self.session.config);
        config.follow_update(update);
        if let Some(mode) = &update.permission_mode {
            self.send(acp::SessionUpdate::CurrentModeUpdate(
                acp::CurrentModeUpdate::new(mode.clone()),
            ))?;
        }
        self.send(acp::SessionUpdate::ConfigOptionUpdate(
            acp::ConfigOptionUpdate::new(config.options()),
        ))
    }

    fn ask(&mut self, ask: pb::Interaction) {
        if !self.answered.insert(ask.id.clone()) {
            return;
        }
        self.replies.push(
            ask::answer(
                self.session,
                self.client.clone(),
                self.wants.elicitation,
                ask,
            )
            .boxed(),
        );
    }
}
