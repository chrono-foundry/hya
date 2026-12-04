use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use hya_tool::host_runtime::HostError;
use hya_tool::{effects::EffectClass, project_scope::resolve_path};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::{
    HookMatcher, HookMode, HookPoint, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
    NativeToolBeforeInput, NativeToolBeforeOutcome, NativeToolResult,
};

/// A host tool-hook callback receiving an immutable shared payload.
#[async_trait]
pub(crate) trait HostHook: Send + Sync {
    /// Diagnostic hook identity.
    fn id(&self) -> &str;

    /// Track accepted observations until delivery for sources with a graceful shutdown.
    fn track_observation(&self) -> ControlFlow<(), Option<TaskTrackerToken>> {
        ControlFlow::Continue(None)
    }

    /// Enqueue a before observation directly when the callback owns its queue.
    fn enqueue_before(&self, _input: &NativeToolBeforeInput) -> bool {
        false
    }

    /// Enqueue an after observation directly when the callback owns its queue.
    fn enqueue_after(&self, _input: &NativeToolAfterInput) -> bool {
        false
    }

    /// Observe or intercept a proposed tool call.
    async fn before(
        &self,
        _input: Arc<NativeToolBeforeInput>,
    ) -> Result<BeforeHookOutcome, HostError> {
        Ok(BeforeHookOutcome::Continue)
    }

    /// Observe or rewrite the tool result.
    async fn after(
        &self,
        _input: Arc<NativeToolAfterInput>,
    ) -> Result<Option<NativeToolResult>, HostError> {
        Ok(None)
    }
}

/// Result of a before interceptor. A grant skips only this interceptor.
pub(crate) enum BeforeHookOutcome {
    /// Continue with the current arguments.
    Continue,
    /// Replace the arguments seen by the next hook and tool body.
    Rewrite(serde_json::Value),
    /// End dispatch and refuse the call.
    Veto(String),
    /// Continue and cache this hook's assent until the turn ends.
    Grant {
        /// Limit the grant to calls with a path inside this directory.
        directory: Option<PathBuf>,
    },
}

/// A single declared hook, retained across chain and turn bindings.
#[derive(Clone)]
pub(crate) struct HostToolHook(Arc<Registration>);

struct Registration {
    id: u64,
    point: HookPoint,
    matcher: HookMatcher,
    mode: HookMode,
    callback: Arc<dyn HostHook>,
    stateful: bool,
    cache_grants: bool,
    observations: OnceLock<mpsc::UnboundedSender<(Observation, Option<TaskTrackerToken>)>>,
}

impl HostToolHook {
    /// Register a host callback at a tool execution point.
    pub fn new(
        point: HookPoint,
        matcher: HookMatcher,
        mode: HookMode,
        callback: Arc<dyn HostHook>,
    ) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self(Arc::new(Registration {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            point,
            matcher,
            mode,
            callback,
            stateful: false,
            cache_grants: false,
            observations: OnceLock::new(),
        }))
    }

    /// Adapt ABI v2 hooks, which can stage session changes during completion.
    pub(crate) fn native(
        point: HookPoint,
        matcher: HookMatcher,
        mode: HookMode,
        callback: Arc<dyn NativeHook>,
    ) -> Self {
        Self::new(point, matcher, mode, Arc::new(NativeToolHook(callback))).ordered_completion()
    }

    /// Run an interceptor in the session's ordered completion phase.
    #[must_use]
    pub(crate) fn ordered_completion(mut self) -> Self {
        Arc::get_mut(&mut self.0)
            .unwrap_or_else(|| unreachable!("configure registration before sharing"))
            .stateful = true;
        self
    }

    /// Serialize cache misses for this grant-producing registration.
    #[must_use]
    pub(crate) fn caching_grants(mut self) -> Self {
        Arc::get_mut(&mut self.0)
            .unwrap_or_else(|| unreachable!("configure registration before sharing"))
            .cache_grants = true;
        self
    }

    pub(super) fn handles(&self, point: HookPoint) -> bool {
        self.0.point == point
    }

    pub(super) fn matches(
        &self,
        name: &str,
        effect: Option<EffectClass>,
        notices: Option<bool>,
    ) -> bool {
        self.0.matcher.matches_tool(name, effect)
            && notices.is_none_or(|notices| self.0.matcher.matches_notices(notices))
    }

    pub(super) fn requires_ordered_completion(&self) -> bool {
        self.0.matcher.uses_notices() || (self.0.mode == HookMode::Intercept && self.0.stateful)
    }

    pub(super) fn needs_before_effects(&self, name: &str, parallel: bool) -> bool {
        self.0.point == HookPoint::ToolExecuteBefore
            && self.0.matcher.matches_name(name)
            && (self.0.matcher.uses_effect()
                || self.0.cache_grants
                || (parallel && self.0.mode == HookMode::Intercept))
    }

    pub(super) async fn before(
        &self,
        input: &Arc<NativeToolBeforeInput>,
        cache: &TurnHookGrants,
        effect: Option<EffectClass>,
        workdir: &Path,
    ) -> BeforeHookOutcome {
        if self.0.mode == HookMode::Observe {
            if !self.0.callback.enqueue_before(input) {
                self.observe(Observation::Before(Arc::clone(input)));
            }
            return BeforeHookOutcome::Continue;
        }
        if self.0.cache_grants {
            let grants = cache.for_hook(self.0.id);
            let mut grants = grants.lock().await;
            if grants
                .iter()
                .any(|grant| grant.matches(input, effect, workdir))
            {
                return BeforeHookOutcome::Continue;
            }
            let outcome = self.intercept_before(input).await;
            if let BeforeHookOutcome::Grant { directory } = outcome {
                let directory = match directory {
                    Some(path) => match workdir.join(path).canonicalize() {
                        Ok(path) if path.is_dir() => Some(path),
                        _ => return BeforeHookOutcome::Continue,
                    },
                    None => None,
                };
                let grant = CachedHookGrant {
                    tool: input.tool.clone(),
                    effect,
                    directory,
                };
                if grant.matches(input, effect, workdir) {
                    grants.push(grant);
                }
                return BeforeHookOutcome::Continue;
            }
            return outcome;
        }
        match self.intercept_before(input).await {
            BeforeHookOutcome::Grant { .. } => {
                tracing::warn!(
                    hook_id = self.0.callback.id(),
                    "hook returned a grant without cache_grants"
                );
                BeforeHookOutcome::Continue
            }
            outcome => outcome,
        }
    }

    async fn intercept_before(&self, input: &Arc<NativeToolBeforeInput>) -> BeforeHookOutcome {
        match self.0.callback.before(Arc::clone(input)).await {
            Ok(outcome) => outcome,
            Err(error) => {
                warn(
                    self.0.callback.as_ref(),
                    HookPoint::ToolExecuteBefore,
                    &error,
                );
                BeforeHookOutcome::Continue
            }
        }
    }

    pub(super) async fn after(
        &self,
        input: &Arc<NativeToolAfterInput>,
    ) -> Option<NativeToolResult> {
        if self.0.mode == HookMode::Observe {
            if !self.0.callback.enqueue_after(input) {
                self.observe(Observation::After(Arc::clone(input)));
            }
            return None;
        }
        match self.0.callback.after(Arc::clone(input)).await {
            Ok(result) => result,
            Err(error) => {
                warn(
                    self.0.callback.as_ref(),
                    HookPoint::ToolExecuteAfter,
                    &error,
                );
                None
            }
        }
    }

    fn observe(&self, job: Observation) {
        const BATCH: usize = 32;

        let ControlFlow::Continue(token) = self.0.callback.track_observation() else {
            return;
        };
        let sender = self.0.observations.get_or_init(|| {
            let (sender, mut receiver) = mpsc::unbounded_channel();
            let callback = Arc::clone(&self.0.callback);
            let point = self.0.point;
            tokio::spawn(async move {
                let mut batch = Vec::with_capacity(BATCH);
                while receiver.recv_many(&mut batch, BATCH).await != 0 {
                    for (job, _token) in batch.drain(..) {
                        let result = match job {
                            Observation::Before(input) => callback.before(input).await.map(|_| ()),
                            Observation::After(input) => callback.after(input).await.map(|_| ()),
                        };
                        if let Err(error) = result {
                            warn(callback.as_ref(), point, &error);
                        }
                    }
                }
            });
            sender
        });
        let _ = sender.send((job, token));
    }
}

fn warn(hook: &dyn HostHook, point: HookPoint, error: &HostError) {
    tracing::warn!(hook_id = hook.id(), point = point.name(), %error, "hook failed; skipping it");
}

enum Observation {
    Before(Arc<NativeToolBeforeInput>),
    After(Arc<NativeToolAfterInput>),
}

pub(super) struct NativeToolHook(pub(super) Arc<dyn NativeHook>);

#[async_trait]
impl HostHook for NativeToolHook {
    fn id(&self) -> &str {
        self.0.id()
    }

    async fn before(
        &self,
        input: Arc<NativeToolBeforeInput>,
    ) -> Result<BeforeHookOutcome, HostError> {
        let outcome = self.0.tool_execute_before((*input).clone()).await?;
        Ok(match outcome {
            NativeToolBeforeOutcome::Continue { input: next } if next == input.input => {
                BeforeHookOutcome::Continue
            }
            NativeToolBeforeOutcome::Continue { input } => BeforeHookOutcome::Rewrite(input),
            NativeToolBeforeOutcome::Veto { reason } => BeforeHookOutcome::Veto(reason),
        })
    }

    async fn after(
        &self,
        input: Arc<NativeToolAfterInput>,
    ) -> Result<Option<NativeToolResult>, HostError> {
        let NativeToolAfterOutcome::Continue { result } =
            self.0.tool_execute_after((*input).clone()).await?;
        Ok((result != input.result).then_some(result))
    }
}

#[derive(Clone, Default)]
pub(crate) struct TurnHookGrants(Arc<Mutex<HashMap<u64, HookGrants>>>);

/// Grants cached for one hook during a turn.
type HookGrants = Arc<AsyncMutex<Vec<CachedHookGrant>>>;

impl TurnHookGrants {
    fn for_hook(&self, id: u64) -> HookGrants {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(id)
            .or_default()
            .clone()
    }
}

struct CachedHookGrant {
    tool: String,
    effect: Option<EffectClass>,
    directory: Option<PathBuf>,
}

impl CachedHookGrant {
    fn matches(
        &self,
        input: &NativeToolBeforeInput,
        effect: Option<EffectClass>,
        workdir: &Path,
    ) -> bool {
        self.tool == input.tool
            && self.effect == effect
            && self.directory.as_ref().is_none_or(|directory| {
                input
                    .input
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|path| {
                        !path.is_empty()
                            && !path.contains("://")
                            && resolve_path(&workdir.join(path))
                                .is_ok_and(|path| path.starts_with(directory))
                    })
            })
    }
}
