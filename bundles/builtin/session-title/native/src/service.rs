//! [`TitleService`]: one background title call per root session, settled by
//! the host's busy, cancel, and idle checks.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use hya_proto::title::is_default_or_fallback_title;
use hya_proto::{
    AgentName, Event, Message, MessageId, ModelRef, Part, PartId, SessionId, UsagePurpose,
};
use hya_runtime_abi::{HostError, HostRuntime, ModelCallRequest, NativeService, ServiceHealth};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::title::{clean_title_output, only_user_text};

/// Agent whose prompt, model, and reasoning make the title call.
const TITLE_AGENT: &str = "hya-title";

#[derive(Default)]
struct Work {
    /// Sessions queued or in flight.
    pending: HashMap<SessionId, CancellationToken>,
    /// Sessions already attempted or cancelled: one title call per session
    /// in this process, even when the call fails.
    settled: HashSet<SessionId>,
}

/// Titles a root session from its first prompt, once, in the background.
#[derive(Default)]
pub(crate) struct TitleService {
    /// Host runtime and this bundle's Tokio handle, while started.
    started: Mutex<Option<(Arc<dyn HostRuntime>, Handle)>>,
    work: Mutex<Work>,
    idle: Notify,
}

impl TitleService {
    fn work(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue a title call for `session`, whose first model turn requested
    /// `model`. Synchronous, so the session reads busy from the moment the
    /// event is published.
    pub(crate) fn enqueue(self: &Arc<Self>, session: SessionId, model: ModelRef) {
        let Some((runtime, handle)) = self
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let token = {
            let mut work = self.work();
            if !work.settled.insert(session) {
                return;
            }
            let token = CancellationToken::new();
            work.pending.insert(session, token.clone());
            token
        };
        let service = Arc::clone(self);
        handle.spawn(async move {
            tokio::select! {
                biased;
                () = token.cancelled() => {}
                result = title_session(runtime.as_ref(), session, model, &token) => {
                    if let Err(error) = result {
                        tracing::warn!(%session, "automatic session title failed: {error}");
                    }
                }
            }
            service.work().pending.remove(&session);
            service.idle.notify_waiters();
        });
    }
}

#[async_trait]
impl NativeService for TitleService {
    fn id(&self) -> &str {
        "session-title"
    }

    async fn start(&self, runtime: Arc<dyn HostRuntime>) -> Result<(), HostError> {
        // Polled on this bundle's runtime, so title calls run there.
        *self.started.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((runtime, Handle::current()));
        Ok(())
    }

    async fn stop(&self) -> Result<(), HostError> {
        self.started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        for token in self.work().pending.values() {
            token.cancel();
        }
        Ok(())
    }

    async fn health(&self) -> ServiceHealth {
        if self
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            ServiceHealth::healthy("ready")
        } else {
            ServiceHealth::unhealthy("stopped")
        }
    }

    fn is_session_busy(&self, session: SessionId) -> bool {
        self.work().pending.contains_key(&session)
    }

    fn cancel_session(&self, session: SessionId) -> bool {
        let mut work = self.work();
        work.settled.insert(session);
        work.pending
            .get(&session)
            .map(CancellationToken::cancel)
            .is_some()
    }

    async fn wait_session_idle(&self, session: SessionId) -> Result<(), HostError> {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.work().pending.contains_key(&session) {
                return Ok(());
            }
            notified.await;
        }
    }
}

/// Title `session` when it is a root whose transcript holds exactly one user
/// message and whose title is unset or a default. A title set while the call
/// ran (a manual rename) wins.
async fn title_session(
    runtime: &dyn HostRuntime,
    session: SessionId,
    turn_model: ModelRef,
    token: &CancellationToken,
) -> Result<(), HostError> {
    let store = runtime.session_store();
    let projection = store.read_projection(session).await?;
    if projection.session.id != Some(session) || projection.session.parent.is_some() {
        return Ok(());
    }
    if has_chosen_title(projection.session.title.as_deref()) {
        return Ok(());
    }
    let Some(user_text) = only_user_text(&projection.session.messages) else {
        return Ok(());
    };
    drop(projection);
    let Some(options) = runtime
        .catalog_reader()
        .agent_call_options(session, &AgentName::new(TITLE_AGENT))
        .await?
    else {
        return Ok(());
    };
    let response = runtime
        .model_caller()
        .complete(
            ModelCallRequest {
                model: Some(options.model.unwrap_or(turn_model)),
                system: options.system,
                messages: vec![Message::User {
                    id: MessageId::new(),
                    parts: vec![Part::Text {
                        id: PartId::new(),
                        text: user_text,
                    }],
                }],
                tools: Vec::new(),
                temperature: Some(0.0),
                max_tokens: Some(128),
                reasoning_effort: options.reasoning,
                json_schema: None,
                purpose: Some(UsagePurpose::Title),
            },
            token.clone(),
        )
        .await?;
    if let Some(tokens) = response.usage.filter(|tokens| !tokens.is_zero()) {
        let usage = Event::UsageRecorded {
            session,
            message: None,
            step: None,
            model: response.model,
            purpose: UsagePurpose::Title,
            tokens,
        };
        // Accounting never fails the work it describes.
        if let Err(error) = store.append_events(session, None, vec![usage]).await {
            tracing::warn!(%session, "title usage record was not appended: {error}");
        }
    }
    let Some(title) = clean_title_output(&response.text) else {
        return Ok(());
    };
    if has_chosen_title(
        store
            .read_projection(session)
            .await?
            .session
            .title
            .as_deref(),
    ) {
        return Ok(());
    }
    store
        .append_events(session, None, vec![Event::SessionTitled { session, title }])
        .await?;
    Ok(())
}

fn has_chosen_title(title: Option<&str>) -> bool {
    title.is_some_and(|title| !is_default_or_fallback_title(title))
}
