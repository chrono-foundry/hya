//! Full mode's side of the rewrite contract (`crate::tool::rewrite`): the
//! services the kernel's reduction and its extensions (the `hya/compaction`
//! bundle) call back into.
//!
//! The contract carries host failures as `ToolError`. Each service here also
//! records the original [`CoreError`] in [`HostErrors`], so a failed rewrite
//! ends the turn with that error (a stale actor claim) rather than a
//! flattened one.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::provider::{CompletionRequest, ProviderError, ProviderRouter, router::ResolvedRoute};
use crate::tool::rewrite::{
    CompactionHooks, ModelHost, ModelWindow, SessionLog, ToolError, Transcript,
    effective_compact_window,
};
use futures::StreamExt as _;
use hya_native_v3_wire::domain::{
    ActorClaim, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Projection,
    SessionId,
};
use tokio_util::sync::CancellationToken;

use super::super::summary::summary_messages;
use super::super::{AgentSpec, SessionEngine};
use super::messages::AttachmentData;
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::request::projection_to_messages;
use crate::engine::hooks::{
    NativeCompactionAfterInput, NativeCompactionBeforeInput, NativeCompactionTrigger,
};
use futures::future::BoxFuture;

/// The window of `model`'s route, when it advertises one, capped by
/// `compact_max_context` for compaction thresholds.
pub(in crate::engine::engine) fn model_window(
    router: &ProviderRouter,
    model: &ModelRef,
    compact_max_context: u32,
) -> Option<ModelWindow> {
    router
        .route(model)
        .as_deref()
        .map(|route| resolved_window(route, compact_max_context))
}

pub(super) fn resolved_window(route: &ResolvedRoute, compact_max_context: u32) -> ModelWindow {
    let caps = route.capabilities();
    ModelWindow {
        max_context: effective_compact_window(caps.max_context, compact_max_context),
        usage_reporting: caps.usage_reporting,
        reasoning_replay: route.reasoning_replay_policy(),
        sends_tool_images: route.sends_tool_images(),
    }
}

/// The last host error one rewrite saw, in its original type.
#[derive(Default)]
pub(in crate::engine::engine) struct HostErrors(Mutex<Option<CoreError>>);

impl HostErrors {
    /// Keep `error` and hand the rewriter its `ToolError` form.
    fn record(&self, error: CoreError) -> ToolError {
        let tool = ToolError::Other(error.to_string());
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        tool
    }

    /// The error a failed rewrite ends with: the host error behind `error`,
    /// when the host raised one.
    pub(in crate::engine::engine) fn into_error(self, error: ToolError) -> CoreError {
        self.0
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| error.into())
    }
}

/// The session log a rewrite appends to, under the turn's actor claim.
pub(in crate::engine::engine) struct TurnLog<'a> {
    pub(in crate::engine::engine) engine: &'a SessionEngine,
    pub(in crate::engine::engine) actor_claim: Option<&'a ActorClaim>,
    pub(in crate::engine::engine) errors: &'a HostErrors,
}

impl SessionLog for TurnLog<'_> {
    fn projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move {
            self.engine
                .store
                .read_projection_shared(session)
                .await
                .map_err(|error| self.errors.record(error.into()))
        })
    }

    fn append<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move {
            self.engine
                .emit_batch_for_actor(self.actor_claim, session, events)
                .await
                .map_err(|error| self.errors.record(error))
        })
    }
}

/// The two compaction hook points of the session's active hook chain. The
/// reduction runs only on overflow and has no summarizer prompt to replace,
/// so a hook's reply is ignored.
impl CompactionHooks for SessionEngine {
    fn before<'a>(&'a self, session: SessionId, tokens: usize) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(hooks) = self.active_hook_dispatcher(session) {
                hooks
                    .compaction_before(NativeCompactionBeforeInput {
                        session,
                        trigger: NativeCompactionTrigger::Overflow,
                        messages_token_estimate: tokens,
                    })
                    .await;
            }
        })
    }

    fn after<'a>(&'a self, session: SessionId, summary_tokens: usize) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(hooks) = self.active_hook_dispatcher(session) {
                hooks
                    .compaction_after(NativeCompactionAfterInput {
                        session,
                        summary_tokens,
                    })
                    .await;
            }
        })
    }
}

/// Maximum wall-clock time allowed for one fail-open auto-rewrite summary call.
const SUMMARIZE_TIMEOUT: Duration = Duration::from_secs(120);

/// A rewrite's side model calls: route-native compaction and fail-open
/// structured summarization.
pub(in crate::engine::engine) struct TurnModels<'a> {
    pub(in crate::engine::engine) engine: &'a SessionEngine,
    pub(in crate::engine::engine) depth: u32,
    pub(in crate::engine::engine) router: &'a ProviderRouter,
    pub(in crate::engine::engine) resolved: Option<(&'a ModelRef, Option<&'a ResolvedRoute>)>,
    pub(in crate::engine::engine) cancel: Option<&'a CancellationToken>,
    pub(in crate::engine::engine) errors: &'a HostErrors,
}

impl ModelHost for TurnModels<'_> {
    fn compact_window<'a>(
        &'a self,
        model: &'a ModelRef,
        messages: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            let window = match self.resolved {
                Some((current, Some(route))) if current == model => {
                    route.compact(model, messages, None).await
                }
                Some((current, None)) if current == model => {
                    Err(ProviderError::UnknownModel(model.to_string()))
                }
                _ => {
                    self.router
                        .compact_if_supported(model, messages, None)
                        .await
                }
            }
            .map_err(|error| self.errors.record(error.into()))?;
            Ok(
                window
                    .map(|window| crate::provider::format_responses_compact_system(&window.items)),
            )
        })
    }

    fn summarize_window<'a>(
        &'a self,
        model: &'a ModelRef,
        system: &'a str,
        user: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Ok(None);
            }
            let budget = match crate::tool::deadline::current() {
                Some(deadline) => {
                    let share = deadline.remaining() / 4;
                    if share < Duration::from_secs(5) {
                        return Ok(None);
                    }
                    SUMMARIZE_TIMEOUT.min(share)
                }
                None => SUMMARIZE_TIMEOUT,
            };
            let request = CompletionRequest {
                model: model.clone(),
                system: Some(system.to_string()),
                messages: vec![Message::User {
                    id: MessageId::new(),
                    parts: vec![Part::Text {
                        id: PartId::new(),
                        text: user.to_string(),
                    }],
                }],
                tools: Vec::new(),
                temperature: None,
                max_output_tokens: None,
                reasoning: None,
                headers: Default::default(),
            };
            let fallback_cancel = CancellationToken::new();
            let cancel = self.cancel.unwrap_or(&fallback_cancel);
            let run = async {
                let _stream_permit = self
                    .engine
                    .admit_model_stream(self.depth, cancel)
                    .await
                    .ok()?;
                let sid = SessionId::new();
                let mid = MessageId::new();
                let mut stream = match self.resolved {
                    Some((current, Some(route))) if current == model => {
                        route.stream(request, sid, mid).await.ok()?
                    }
                    Some((current, None)) if current == model => return None,
                    _ => self.router.stream(request, sid, mid).await.ok()?,
                };
                let mut parts: Vec<(PartId, String)> = Vec::new();
                let mut finish: Option<FinishReason> = None;
                while let Some(item) = stream.next().await {
                    let Ok(event) = item else {
                        return None;
                    };
                    match event {
                        Event::TextStart { part, .. } => {
                            if !parts.iter().any(|(id, _)| *id == part) {
                                parts.push((part, String::new()));
                            }
                        }
                        Event::TextDelta { part, delta, .. } => {
                            if let Some((_, buf)) = parts.iter_mut().find(|(id, _)| *id == part) {
                                buf.push_str(&delta);
                            } else {
                                parts.push((part, delta));
                            }
                        }
                        Event::TextReplace {
                            part,
                            text: replacement,
                            ..
                        } => {
                            if let Some((_, buf)) = parts.iter_mut().find(|(id, _)| *id == part) {
                                *buf = replacement;
                            } else {
                                parts.push((part, replacement));
                            }
                        }
                        Event::ToolInputStart { .. } | Event::ToolCallRequested { .. } => {
                            // Reject summaries that try to invoke tools.
                            return None;
                        }
                        Event::MessageFinished { finish: reason, .. } => finish = Some(reason),
                        _ => {}
                    }
                }
                if !matches!(finish, Some(FinishReason::Stop)) {
                    return None;
                }
                let text: String = parts.into_iter().map(|(_, buf)| buf).collect();
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            };
            let result = match self.cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    summary = tokio::time::timeout(budget, run) => summary.ok().flatten(),
                },
                None => tokio::time::timeout(budget, run).await.ok().flatten(),
            };
            Ok(result)
        })
    }
}

/// The messages a full-mode round sends: the agent's rendering of the
/// projection. A rewrite only removes context, so the round's prompt images
/// cover every projection the rewrite produces.
pub(in crate::engine::engine) struct TurnTranscript<'a> {
    pub(in crate::engine::engine) agent: &'a AgentSpec,
    pub(in crate::engine::engine) model: &'a ModelRef,
    pub(in crate::engine::engine) attachments: &'a AttachmentData,
}

impl Transcript for TurnTranscript<'_> {
    fn messages<'a>(
        &'a self,
        projection: &'a Projection,
    ) -> BoxFuture<'a, Result<Vec<Message>, ToolError>> {
        Box::pin(async move {
            Ok(projection_to_messages(
                &self.agent.name,
                projection,
                self.model,
                self.attachments,
            ))
        })
    }
}

/// What `/summarize` folds: the session's current context window.
pub(in crate::engine::engine) struct WindowTranscript;

impl Transcript for WindowTranscript {
    fn messages<'a>(
        &'a self,
        projection: &'a Projection,
    ) -> BoxFuture<'a, Result<Vec<Message>, ToolError>> {
        Box::pin(async move {
            summary_messages(projection).map_err(|error| ToolError::Other(error.to_string()))
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::provider::{
        Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
    };
    use crate::store::SessionStore;
    use crate::tool::permission::{PermissionPlane, PermissionRules};
    use crate::tool::rewrite::ModelHost as _;
    use async_trait::async_trait;
    use futures::stream;
    use hya_native_v3_wire::domain::{Event, FinishReason, MessageId, ModelRef, PartId, SessionId};
    use tokio_util::sync::CancellationToken;

    use super::{HostErrors, TurnModels};
    use crate::engine::EventBus;
    use crate::engine::engine::{SessionEngine, StreamGovernorPolicy};

    struct ScriptedEventsProvider {
        batches: Mutex<Vec<Vec<Event>>>,
        opens: AtomicUsize,
    }

    impl ScriptedEventsProvider {
        fn new(batches: Vec<Vec<Event>>) -> Self {
            Self {
                batches: Mutex::new(batches),
                opens: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Provider for ScriptedEventsProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
            Some(Capabilities {
                max_context: 100_000,
                ..Capabilities::default()
            })
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
            _session: SessionId,
            _message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let events = self.batches.lock().unwrap().remove(0);
            let mapped = events.into_iter().map(Ok).collect::<Vec<_>>();
            Ok(Box::pin(stream::iter(mapped)))
        }
    }

    async fn test_engine(provider: Arc<dyn Provider>) -> (SessionEngine, Arc<ProviderRouter>) {
        let store = SessionStore::connect_memory().await.unwrap();
        let router = Arc::new(ProviderRouter::new().with(provider));
        let runtime = crate::engine::test_support::runtime(crate::tool::ToolRegistry::default());
        let (perm, _rx) = PermissionPlane::new(PermissionRules::default());
        let engine = SessionEngine::new(
            store,
            Arc::clone(&router),
            runtime,
            perm,
            EventBus::default(),
        );
        (engine, router)
    }

    #[tokio::test]
    async fn summarize_window_rejects_eof_without_message_finished_and_preserves_parts_on_text_replace()
     {
        let session = SessionId::new();
        let msg = MessageId::new();
        let p1 = PartId::new();
        let p2 = PartId::new();
        let model = ModelRef::new("fake/model");

        let provider = Arc::new(ScriptedEventsProvider::new(vec![
            // 1. Truncated stream: TextDelta then EOF without MessageFinished.
            vec![Event::TextDelta {
                session,
                message: msg,
                part: p1,
                delta: "truncated summary".into(),
            }],
            // 2. Multi-part stream: TextReplace targets only p2, leaving p1 intact.
            vec![
                Event::TextDelta {
                    session,
                    message: msg,
                    part: p1,
                    delta: "Part 1 intact.\n".into(),
                },
                Event::TextDelta {
                    session,
                    message: msg,
                    part: p2,
                    delta: "draft part 2".into(),
                },
                Event::TextReplace {
                    session,
                    message: msg,
                    part: p2,
                    text: "Part 2 finalized.".into(),
                },
                Event::MessageFinished {
                    session,
                    message: msg,
                    role: hya_native_v3_wire::domain::Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: None,
                    cause: None,
                },
            ],
        ]));
        let (engine, router) = test_engine(provider).await;
        let errors = HostErrors::default();
        let models = TurnModels {
            engine: &engine,
            depth: 0,
            router: &router,
            resolved: None,
            cancel: None,
            errors: &errors,
        };

        let eof_result = models.summarize_window(&model, "sys", "usr").await.unwrap();
        assert_eq!(
            eof_result, None,
            "EOF without MessageFinished must not persist truncated text"
        );

        let replaced = models.summarize_window(&model, "sys", "usr").await.unwrap();
        assert_eq!(
            replaced.as_deref(),
            Some("Part 1 intact.\nPart 2 finalized."),
            "TextReplace must replace only its target part"
        );
    }

    #[tokio::test]
    async fn summarize_window_obeys_stream_governor_admission_limit() {
        let session = SessionId::new();
        let msg = MessageId::new();
        let p1 = PartId::new();
        let model = ModelRef::new("fake/model");

        let provider = Arc::new(ScriptedEventsProvider::new(vec![vec![
            Event::TextDelta {
                session,
                message: msg,
                part: p1,
                delta: "admitted summary".into(),
            },
            Event::MessageFinished {
                session,
                message: msg,
                role: hya_native_v3_wire::domain::Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ]]));
        let (engine, router) = test_engine(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let mut policy = StreamGovernorPolicy::default();
        policy.depths[0].streams = 1;
        policy.wait_timeout = Duration::from_secs(5);
        engine.configure_stream_governor(policy).unwrap();

        let cancel = CancellationToken::new();
        let held = engine.admit_model_stream(0, &cancel).await.unwrap();
        assert_eq!(engine.stream_governor_metrics()[0].streams.active, 1);

        let engine_arc = Arc::new(engine);
        let engine_task = Arc::clone(&engine_arc);
        let router_task = Arc::clone(&router);
        let model_task = model.clone();
        let handle = tokio::spawn(async move {
            let errors = HostErrors::default();
            let models = TurnModels {
                engine: &engine_task,
                depth: 0,
                router: &router_task,
                resolved: None,
                cancel: None,
                errors: &errors,
            };
            models
                .summarize_window(&model_task, "sys", "usr")
                .await
                .unwrap()
        });

        // While the sole stream permit is held, summarize_window must wait and
        // not open the provider stream.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            provider.opens.load(Ordering::SeqCst),
            0,
            "summarize_window must wait for stream governor admission"
        );

        drop(held);
        let summary = handle.await.unwrap();
        assert_eq!(summary.as_deref(), Some("admitted summary"));
        assert_eq!(provider.opens.load(Ordering::SeqCst), 1);
        assert_eq!(engine_arc.stream_governor_metrics()[0].streams.admitted, 2);
        assert_eq!(engine_arc.stream_governor_metrics()[0].streams.active, 0);
    }
}
