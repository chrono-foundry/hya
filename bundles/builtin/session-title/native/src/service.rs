//! [`TitleService`]: one background title call per interactive root session,
//! settled by the host's busy, cancel, and idle checks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use hya_proto::title::is_default_or_fallback_title;
use hya_proto::{
    AgentName, Event, Message, MessageId, ModelRef, Part, PartId, SessionId, TokenUsage,
    UsagePurpose,
};
use hya_runtime_abi::{
    HostError, HostRuntime, ModelCallRequest, ModelStreamChunk, NativeService, ServiceHealth,
};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::title::{clean_title_output, only_user_text};

/// Agent whose prompt, model, and reasoning make the title call.
const TITLE_AGENT: &str = "hya-title";

/// Default upper bound per session tracking set so long-lived daemons cannot leak memory.
const DEFAULT_TRACKED_CAP: usize = 4_096;

/// Bounded insertion-ordered set of session IDs (FIFO eviction at capacity).
struct BoundedSessionSet {
    cap: usize,
    set: HashSet<SessionId>,
    order: VecDeque<SessionId>,
}

impl BoundedSessionSet {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn contains(&self, session: &SessionId) -> bool {
        self.set.contains(session)
    }

    fn insert(&mut self, session: SessionId) -> bool {
        if self.set.contains(&session) {
            return false;
        }
        while self.set.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.set.remove(&oldest);
        }
        self.set.insert(session);
        self.order.push_back(session);
        true
    }

    fn remove(&mut self, session: &SessionId) -> bool {
        let removed = self.set.remove(session);
        if removed && self.order.len() > self.cap.saturating_mul(2) {
            let set = &self.set;
            self.order.retain(|id| set.contains(id));
        }
        removed
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.set.len()
    }
}

struct PendingTask {
    token: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

struct Work {
    /// Sessions queued or in flight.
    pending: HashMap<SessionId, PendingTask>,
    /// Sessions already attempted, titled, or cancelled: bounded so daemons cannot leak.
    settled: BoundedSessionSet,
    /// Child sessions observed from `SessionCreated` or projection reads (skip spawning tasks).
    known_children: BoundedSessionSet,
    /// Sessions suppressed from auto-titling (`Restore` turns and headless `hya exec` runs).
    suppressed: BoundedSessionSet,
}

impl Work {
    fn with_cap(cap: usize) -> Self {
        Self {
            pending: HashMap::new(),
            settled: BoundedSessionSet::new(cap),
            known_children: BoundedSessionSet::new(cap),
            suppressed: BoundedSessionSet::new(cap),
        }
    }
}

impl Default for Work {
    fn default() -> Self {
        Self::with_cap(DEFAULT_TRACKED_CAP)
    }
}

/// Titles an interactive root session from its first prompt, once, in the background.
#[derive(Default)]
pub(crate) struct TitleService {
    /// Host runtime and this bundle's Tokio handle, while started.
    started: Mutex<Option<(Arc<dyn HostRuntime>, Handle)>>,
    work: Mutex<Work>,
    idle: Notify,
}

impl TitleService {
    #[cfg(test)]
    pub(crate) fn with_cap(cap: usize) -> Self {
        Self {
            started: Mutex::new(None),
            work: Mutex::new(Work::with_cap(cap)),
            idle: Notify::new(),
        }
    }

    fn work(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a known child session synchronously so later `MessageStarted`
    /// events skip spawning wasted projection-read tasks.
    pub(crate) fn mark_child(&self, session: SessionId) {
        self.work().known_children.insert(session);
    }

    /// Record a session that already has a non-default title so its first turn
    /// skips spawning a projection-read task.
    pub(crate) fn mark_settled(&self, session: SessionId) {
        self.work().settled.insert(session);
    }

    /// Suppress auto-titling for `session` (e.g. `Restore` turns or headless
    /// `hya exec` runs) and cancel any pending call for it.
    pub(crate) fn suppress(&self, session: SessionId) {
        let mut work = self.work();
        work.suppressed.insert(session);
        if let Some(task) = work.pending.get(&session) {
            task.token.cancel();
        }
    }

    /// Evict a deleted/ended session from tracking sets and cancel any
    /// in-flight title call so long-lived daemons do not retain dead IDs.
    pub(crate) fn evict_session(&self, session: SessionId) {
        let mut work = self.work();
        if let Some(task) = work.pending.get(&session) {
            task.token.cancel();
        }
        work.settled.remove(&session);
        work.known_children.remove(&session);
        work.suppressed.remove(&session);
    }

    #[cfg(test)]
    pub(crate) fn settled_len(&self) -> usize {
        self.work().settled.len()
    }

    #[cfg(test)]
    pub(crate) fn is_settled(&self, session: SessionId) -> bool {
        self.work().settled.contains(&session)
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
        let mut work = self.work();
        if work.known_children.contains(&session)
            || work.suppressed.contains(&session)
            || !work.settled.insert(session)
        {
            return;
        }
        let token = CancellationToken::new();
        let service = Arc::clone(self);
        let task_token = token.clone();
        let join = handle.spawn(async move {
            let result =
                title_session(runtime.as_ref(), &service, session, model, &task_token).await;
            if let Err(error) = result
                && !matches!(error, HostError::Cancelled)
            {
                tracing::warn!(%session, "automatic session title failed: {error}");
            }
            service.work().pending.remove(&session);
            service.idle.notify_waiters();
        });
        work.pending.insert(
            session,
            PendingTask {
                token,
                handle: Some(join),
            },
        );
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
        let handles: Vec<JoinHandle<()>> = {
            let mut work = self.work();
            work.pending
                .values_mut()
                .filter_map(|task| {
                    task.token.cancel();
                    task.handle.take()
                })
                .collect()
        };
        for handle in handles {
            let _ = handle.await;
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
            .map(|task| task.token.cancel())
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

/// Title `session` when it is an interactive root whose transcript holds
/// exactly one user message and whose title is unset or a default. A title set
/// while the call ran (a manual rename) wins. Partial token usage is always
/// recorded even when the title stream errors or is cancelled.
async fn title_session(
    runtime: &dyn HostRuntime,
    service: &TitleService,
    session: SessionId,
    turn_model: ModelRef,
    token: &CancellationToken,
) -> Result<(), HostError> {
    if token.is_cancelled() {
        return Err(HostError::Cancelled);
    }
    let store = runtime.session_store();
    let projection = tokio::select! {
        biased;
        () = token.cancelled() => return Err(HostError::Cancelled),
        result = store.read_projection(session) => result?,
    };
    if projection.session.id != Some(session) {
        return Ok(());
    }
    if projection.session.parent.is_some() {
        let mut work = service.work();
        work.settled.remove(&session);
        work.known_children.insert(session);
        return Ok(());
    }
    if has_chosen_title(projection.session.title.as_deref()) {
        return Ok(());
    }
    let Some(user_text) = only_user_text(&projection.session.messages) else {
        return Ok(());
    };
    drop(projection);
    let title_agent = AgentName::new(TITLE_AGENT);
    let options = tokio::select! {
        biased;
        () = token.cancelled() => return Err(HostError::Cancelled),
        result = runtime.catalog_reader().agent_call_options(session, &title_agent) => result?,
    };
    let Some(options) = options else {
        return Ok(());
    };
    let target_model = options.model.unwrap_or(turn_model);
    let request = ModelCallRequest {
        model: Some(target_model.clone()),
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
    };
    let mut rx = runtime
        .model_caller()
        .stream(request, token.clone())
        .await?;
    let mut text = String::new();
    let mut usage: Option<TokenUsage> = None;
    let mut stream_err: Option<HostError> = None;
    loop {
        let next = tokio::select! {
            biased;
            () = token.cancelled() => {
                stream_err = Some(HostError::Cancelled);
                break;
            }
            item = rx.recv() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item {
            Ok(ModelStreamChunk::TextDelta(delta)) => text.push_str(&delta),
            Ok(ModelStreamChunk::Usage(tokens)) => usage = Some(tokens),
            Ok(
                ModelStreamChunk::ReasoningDelta(_)
                | ModelStreamChunk::ToolCall(_)
                | ModelStreamChunk::Finished(_),
            ) => {}
            Err(error) => {
                stream_err = Some(error);
                break;
            }
        }
    }
    // Always bill partial token usage even when the stream errored or was cancelled.
    if let Some(tokens) = usage.filter(|tokens| !tokens.is_zero()) {
        let usage_event = Event::UsageRecorded {
            session,
            message: None,
            step: None,
            model: target_model,
            purpose: UsagePurpose::Title,
            tokens,
        };
        // Accounting never fails the work it describes.
        if let Err(error) = store.append_events(session, None, vec![usage_event]).await {
            tracing::warn!(%session, "title usage record was not appended: {error}");
        }
    }
    if let Some(error) = stream_err {
        return Err(error);
    }
    let Some(title) = clean_title_output(&text) else {
        return Ok(());
    };
    if token.is_cancelled() {
        return Err(HostError::Cancelled);
    }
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
