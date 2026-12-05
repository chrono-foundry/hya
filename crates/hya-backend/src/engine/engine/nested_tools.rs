//! Engine side of [`hya_tool::NestedToolPlane`]: one model tool call running
//! the other tools of its agent's compiled view.
//!
//! Everything is captured when the calling tool's context is built, because
//! a bundle process reaches the plane from a host-capability task that has
//! none of the turn's task-local state (activation hooks included).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hya_native_v3_wire::domain::event::FileStamp;
use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, FinishReason, MessageId, ModelRef, PartProjection, Role, SessionId,
    SessionKind, ToolCallId, ToolSchema,
};
use hya_provider::ReasoningEffort;
use hya_tool::{
    Action, NestedAgentRunOutcome, NestedAgentRunRequest, NestedTools, Notices, Resource, ToolCtx,
    ToolError, ToolOperation, ToolPermission,
};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::task::TaskTracker;

use super::stream_governor::StreamGovernor;
use super::tool_completion::ToolHookContext;
use super::tool_reservation::{Footprint, Reservation, ToolReservation, WORKSPACE};
use super::turn::tool_gate::{call_effects, execute_body};
use super::{AgentSpec, CreateSession, SessionEngine, authorize_tool_call};
use crate::core::kernel::file_snapshot;
use crate::engine::TurnBinding;
use crate::engine::category::{apply_agent_model_preference, resolve_configured_agent_model};
use crate::engine::hooks::{HookChain, TurnHookGrants};
use crate::engine::runtime_registry::CompiledResourceView;
use crate::engine::store_bridge::ToolResultBatch;
use futures::future::BoxFuture;

/// What one model tool call needs to dispatch nested calls.
pub(super) struct TurnNestedTools {
    pub(super) engine: Arc<SessionEngine>,
    pub(super) binding: TurnBinding,
    pub(super) resources: Arc<CompiledResourceView>,
    pub(super) agent: AgentName,
    pub(super) session: SessionId,
    pub(super) depth: u32,
    pub(super) overloaded: Arc<AtomicBool>,
    pub(super) leaf: std::sync::Weak<std::sync::Mutex<Option<super::stream_governor::Permit>>>,
    pub(super) message: MessageId,
    pub(super) actor_claim: Option<ActorClaim>,
    pub(super) external_dirs: Arc<[PathBuf]>,
    pub(super) workspace: super::roots::SessionWorkspace,
    pub(super) activation_hooks: Option<Arc<HookChain>>,
    pub(super) before_hooks: Option<Arc<HookChain>>,
    pub(super) after_hooks: Option<Arc<HookChain>>,
    pub(super) hook_grants: TurnHookGrants,
    pub(super) shell_jobs: TaskTracker,
    pub(super) parent_reservation: Arc<std::sync::Mutex<std::sync::Weak<ToolReservation>>>,
    /// Canonical name of the calling tool.
    pub(super) caller: String,
    /// Nested observations to commit with the calling tool's result.
    pub(super) stamps: Arc<Mutex<BTreeMap<String, FileStamp>>>,
    /// The calling tool's context, with `nested` disconnected.
    pub(super) base: ToolCtx,
    /// `tool.visibility` hook outcome captured when the calling tool started.
    pub(super) visibility: crate::engine::hooks::ToolVisibilityOutcome,
}

impl TurnNestedTools {
    fn release_leaf(&self) {
        if let Some(leaf) = self.leaf.upgrade() {
            leaf.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
        }
    }
}

fn core_error(error: crate::core::error::CoreError) -> ToolError {
    match error {
        crate::core::CoreError::Cancelled => ToolError::Cancelled,
        crate::core::CoreError::Tool(error) if matches!(&*error, ToolError::Overloaded(_)) => {
            ToolError::Overloaded(error.to_string())
        }
        other => ToolError::Other(other.to_string()),
    }
}

// `NestedTools` is hya-tool's `#[async_trait]` trait. Each method spells out the
// expanded early-bound signature and returns a future boxed by an inherent fn,
// so rustc proves its `Send` once instead of under async_trait's where-clauses.
impl NestedTools for TurnNestedTools {
    fn list(&self) -> Vec<ToolSchema> {
        self.resources
            .tool_schemas()
            .into_iter()
            // A bundle tool is advertised under a view name that differs from
            // its own `name()`, so compare the resolved tool, not the schema.
            .filter(|schema| {
                self.resources
                    .resolve_tool(schema.name.as_str())
                    .is_none_or(|resolved| {
                        resolved.tool.name() != self.caller
                            && super::turn::messages::tool_visible_by_outcome(
                                schema.name.as_str(),
                                resolved.tool.name(),
                                &self.visibility,
                            )
                    })
            })
            .collect()
    }

    fn namespaces(&self) -> Vec<hya_tool::ToolNamespace> {
        let mut namespaces = BTreeMap::new();
        for schema in self.list() {
            if let Some(namespace) = self
                .resources
                .resolve_tool(schema.name.as_str())
                .and_then(|resolved| resolved.namespace().cloned())
            {
                namespaces.insert(namespace.name.clone(), namespace);
            }
        }
        namespaces
            .into_values()
            .map(|namespace| (*namespace).clone())
            .collect()
    }

    fn call<'life0, 'life1, 'async_trait>(
        &'life0 self,
        name: &'life1 str,
        input: Value,
    ) -> BoxFuture<'async_trait, Result<Value, ToolError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.run_call(name, input)
    }

    /// `"<session>:<file revision>"` after reconciling the session's record
    /// under the turn's actor claim. Stamps of earlier nested calls are not in
    /// the log yet; they count as known so they are not reported as external.
    fn workspace_state<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<Option<String>, ToolError>>
    where
        'life0: 'async_trait,
    {
        self.workspace_revision()
    }

    fn run_agent<'life0, 'async_trait>(
        &'life0 self,
        request: NestedAgentRunRequest,
    ) -> BoxFuture<'async_trait, Result<NestedAgentRunOutcome, ToolError>>
    where
        'life0: 'async_trait,
    {
        self.run_child_agent(request)
    }
}

impl TurnNestedTools {
    fn run_call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let resolved = self
                .resources
                .resolve_tool(name)
                .ok_or_else(|| ToolError::Other(format!("unknown tool: {name}")))?;
            if resolved.tool.name() == self.caller {
                return Err(ToolError::Input(format!(
                    "tool `{name}` cannot call itself"
                )));
            }
            self.release_leaf();
            let call = ToolCallId::new();
            let mut hook_context = ToolHookContext {
                effect: self
                    .before_hooks
                    .as_ref()
                    .filter(|hooks| hooks.needs_before_effects(name, false))
                    .map(|_| call_effects(&self.binding, &resolved, &input, None).effect_class),
                session: self.session,
                message: self.message,
                call,
                tool: name,
            };
            let input = if let Some(hooks) = &self.before_hooks {
                self.engine
                    .validate_actor_claim(self.actor_claim.as_ref())
                    .await
                    .map_err(core_error)?;
                let rewritten = tokio::select! {
                    biased;
                    () = self.base.cancel.cancelled() => return Err(ToolError::Cancelled),
                    result = hook_context.apply_tool_execute_before_hooks(
                        hooks, input, &self.hook_grants, self.binding.workdir(),
                    ) => result,
                };
                if self
                    .activation_hooks
                    .as_ref()
                    .is_some_and(|hooks| !hooks.is_healthy())
                {
                    return Err(ToolError::Cancelled);
                }
                rewritten
                    .map_err(|reason| ToolError::Other(format!("blocked by plugin: {reason}")))?
            } else {
                input
            };
            let reported = if let Some(query) = &resolved.effect_query {
                let candidates = [hya_tool::effects::Candidate {
                    input: &input,
                    raw: None,
                }];
                let mut effects = tokio::select! {
                    biased;
                    () = self.base.cancel.cancelled() => return Err(ToolError::Cancelled),
                    result = query.query(self.binding.workdir(), &candidates) => result?,
                };
                effects.pop()
            } else {
                None
            };
            let permission = self
                .engine
                .tool_call_permission(
                    &self.binding,
                    self.session,
                    &self.agent,
                    &self.external_dirs,
                    &self.workspace,
                    self.activation_hooks.as_ref(),
                )
                .await
                .map_err(core_error)?;
            let (authorized, mut generation) =
                authorize_tool_call(&resolved, &input, &permission, self.message, call, false)
                    .await?;
            let mut ctx = ToolCtx {
                permission: authorized,
                operation: ToolOperation::from_tool_call(call).with_actor_claim(self.actor_claim),
                ..self.base.clone()
            };
            hook_context.effect = self.after_hooks.as_ref().map(|_| {
                call_effects(&self.binding, &resolved, &input, reported.as_ref()).effect_class
            });
            let mut after_hooks = self
                .after_hooks
                .as_deref()
                .filter(|hooks| hooks.has_tool_after(name, hook_context.effect));
            let mut input_for_after = after_hooks.map(|_| input.clone());
            let mut input = input;
            let staged_guard = self.engine.open_staged_events(self.session, call);
            let started = std::time::Instant::now();
            let execution = super::turn::tool_gate::ExecutionContext::default();
            let (result, mut capture, mut reservation) = loop {
                let classify = || {
                    Footprint::new(
                        call_effects(&self.binding, &resolved, &input, reported.as_ref()),
                        resolved.tool.name(),
                        &input,
                        self.binding.workdir(),
                        &self.workspace.roots,
                    )
                };
                let parent = self
                    .parent_reservation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .upgrade();
                let bundle_slot = hya_tool::tool_host::acquire_bundle_slot(
                    resolved.bundle_slots.as_ref(),
                    &ctx.cancel,
                )
                .await?;
                let reservation = if StreamGovernor::orchestrates(&resolved) {
                    None
                } else {
                    match WORKSPACE
                        .reserve(&ctx.cancel, classify, parent, None)
                        .await?
                    {
                        Reservation::Held(reservation) => reservation,
                        Reservation::Stale => unreachable!("nested calls have no cached footprint"),
                    }
                };
                let name = resolved.tool.name();
                let mut capture = if matches!(name, "bash" | "shell")
                    && call_effects(&self.binding, &resolved, &input, reported.as_ref()).exclusivity
                        != hya_tool::effects::Exclusivity::Exclusive
                {
                    file_snapshot::FileCapture::default()
                } else {
                    Box::pin(file_snapshot::FileCapture::full_watched(
                        name,
                        &input,
                        self.binding.workdir(),
                        &self.engine.workspace_watches,
                    ))
                    .await
                };
                if let Some(reported) = &reported {
                    super::turn::tool_gate::capture_reported_writes(
                        &mut capture,
                        &ctx,
                        &reported.writes,
                    )
                    .await;
                }
                self.engine
                    .validate_actor_claim(self.actor_claim.as_ref())
                    .await
                    .map_err(core_error)?;
                let result = permission
                    .dispatch(generation, async {
                        let _permit = self.engine.stream_governor.leaf(
                            &resolved,
                            self.session,
                            self.depth,
                        )?;
                        staged_guard
                            .scope(execute_body(
                                &permission,
                                &resolved,
                                &ctx,
                                std::mem::take(&mut input),
                                reservation.as_ref(),
                                &self.shell_jobs,
                                &self.engine,
                                self.message,
                                self.depth,
                                &execution,
                                bundle_slot,
                            ))
                            .await
                    })
                    .await;
                if let Some(result) = result {
                    break (result, capture, reservation);
                }
                // Approval can wait for the user. Reacquire and recapture after it.
                drop(reservation);
                (ctx.permission, generation) =
                    authorize_tool_call(&resolved, &input, &permission, self.message, call, false)
                        .await?;
            };
            execution
                .take_secondary(&mut reservation, &mut capture)
                .await;
            if matches!(&result, Err(ToolError::Overloaded(_))) {
                self.overloaded.store(true, Ordering::Relaxed);
            }
            let time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let parallel_replacement = if after_hooks
                .is_some_and(|hooks| !hooks.needs_ordered_tool_after(name, hook_context.effect))
            {
                hook_context
                    .apply_tool_execute_after_hooks(
                        after_hooks
                            .take()
                            .unwrap_or_else(|| unreachable!("matching after hooks")),
                        None,
                        input_for_after
                            .take()
                            .unwrap_or_else(|| unreachable!("matching after input")),
                        &result,
                        time_ms,
                        false,
                        &ctx.cancel,
                    )
                    .await
            } else {
                None
            };
            // File history still belongs to the outer transcript part.
            let completion = self
                .engine
                .lock_tool_completion(self.session, &ctx.cancel)
                .await
                .map_err(core_error)?;
            let notices = execution.notices.get().copied().unwrap_or_else(|| {
                result
                    .as_ref()
                    .map_or(Notices::Allowed, |output| resolved.tool.notices(output))
            });
            let replacement = match (after_hooks, input_for_after) {
                (Some(hooks), Some(input)) => {
                    hook_context
                        .apply_tool_execute_after_hooks(
                            hooks,
                            Some(&staged_guard),
                            input,
                            &result,
                            time_ms,
                            // The calling program can discard this output.
                            false,
                            &ctx.cancel,
                        )
                        .await
                }
                _ => parallel_replacement,
            };
            let (blobs, changed, stamps) = Box::pin(capture.finish(
                &self.engine.store,
                self.session,
                self.message,
                self.base.operation.source_tool_call_id(),
                result.as_ref().ok(),
                (&self.engine.workspace_watches, self.binding.workdir()),
            ))
            .await
            .map_err(core_error)?;
            let events: Vec<_> = changed.into_iter().collect();
            let cancelled = ctx.cancel.is_cancelled()
                || self
                    .activation_hooks
                    .as_ref()
                    .is_some_and(|hooks| !hooks.is_healthy());
            let staged_eligible = result.is_ok() && notices == Notices::Allowed && !cancelled;
            let result = if cancelled {
                Err(ToolError::Cancelled)
            } else {
                replacement.unwrap_or(result)
            };
            let staged = if staged_eligible && result.is_ok() {
                staged_guard.take()
            } else {
                drop(staged_guard);
                Vec::new()
            };
            if !events.is_empty() || !staged.is_empty() {
                self.engine
                    .emit_tool_result_with_staged(
                        self.actor_claim.as_ref(),
                        self.session,
                        ToolResultBatch {
                            blobs,
                            events,
                            staged: Vec::new(),
                        },
                        staged,
                        None,
                        reservation,
                        completion,
                        &ctx.cancel,
                    )
                    .await
                    .map_err(core_error)?;
            } else {
                drop(completion);
            }
            self.stamps
                .lock()
                .await
                .extend(stamps.into_iter().map(|file| (file.path.clone(), file)));
            result
        })
    }

    fn workspace_revision<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            let pending = self.stamps.lock().await.clone();
            let emit = super::stream_round::TurnEmit::new(
                &self.engine,
                self.actor_claim.as_ref(),
                self.session,
            );
            let revision = self
                .engine
                .workspace_watches
                .reconcile(&self.engine.store, &emit, self.session, pending)
                .await
                .map_err(core_error)?;
            Ok(revision.map(|revision| format!("{}:{revision}", self.session)))
        })
    }

    fn run_child_agent<'a>(
        &'a self,
        request: NestedAgentRunRequest,
    ) -> BoxFuture<'a, Result<NestedAgentRunOutcome, ToolError>> {
        Box::pin(async move {
            if !self.resources.has_tool_permission(ToolPermission::Task) {
                return Err(ToolError::Other(
                    "child agent execution is not enabled for this agent".to_string(),
                ));
            }
            let target_agent = request.agent.trim();
            if target_agent.is_empty() {
                return Err(ToolError::Input("agent must be a non-empty string".into()));
            }
            if request.prompt.trim().is_empty() {
                return Err(ToolError::Input("prompt must be a non-empty string".into()));
            }
            let definition = self
                .binding
                .resolve_spawn(self.agent.as_str(), target_agent)
                .map_err(|error| ToolError::Other(error.to_string()))?;
            let stable_id = definition.stable_id.to_owned();

            let permission = self
                .engine
                .tool_call_permission(
                    &self.binding,
                    self.session,
                    &self.agent,
                    &self.external_dirs,
                    &self.workspace,
                    self.activation_hooks.as_ref(),
                )
                .await
                .map_err(core_error)?;
            permission
                .plane()
                .assert(Action::Task, Resource::Agent(stable_id.clone()))
                .await?;

            self.engine
                .validate_actor_claim(self.actor_claim.as_ref())
                .await
                .map_err(core_error)?;

            let parent_projection = self
                .engine
                .read_projection_shared(self.session)
                .await
                .map_err(core_error)?;
            let parent_model = parent_projection
                .session
                .model
                .clone()
                .unwrap_or_else(|| ModelRef::new("hya/offline"));
            let workdir = self.binding.workdir().to_path_buf();
            let base = AgentSpec {
                name: AgentName::new(&stable_id),
                model: parent_model,
                system_prompt: String::new(),
                workdir: workdir.clone(),
                reasoning: None,
            };
            let mut spec = self
                .engine
                .agent_spec_for_binding(&self.binding, &base, &stable_id)
                .map_err(core_error)?;
            let providers = self.engine.provider_snapshot();
            let is_servable = |model: &ModelRef| providers.router().resolve(model).is_some();
            spec = apply_agent_model_preference(
                spec,
                &definition,
                self.binding.agent_model_preference(&stable_id),
                &is_servable,
            );
            if let Some(model) = resolve_configured_agent_model(
                &definition.model_policy,
                &self.engine.model_categories,
                &is_servable,
            ) {
                if model != spec.model && definition.model_policy.reasoning.is_none() {
                    spec.reasoning = None;
                }
                spec.model = model;
            }
            if let Some(requested_model) = request
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                spec.model = ModelRef::new(requested_model);
            }
            if let Some(effort_label) = request
                .effort
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                let effort = ReasoningEffort::parse(effort_label).ok_or_else(|| {
                    ToolError::Input(format!("invalid reasoning effort `{effort_label}`"))
                })?;
                spec.reasoning = Some(effort);
            }

            self.release_leaf();
            let child = self
                .engine
                .create(CreateSession {
                    parent: Some(self.session),
                    agent: AgentName::new(&stable_id),
                    model: spec.model.clone(),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: SessionKind::Project,
                })
                .await
                .map_err(core_error)?;
            self.engine
                .capture_session_bundle_hooks(child, &self.binding, &stable_id)
                .await;
            self.engine
                .admit_user_prompt_with_binding(
                    None,
                    child,
                    request.prompt,
                    &self.binding,
                    &stable_id,
                )
                .await
                .map_err(core_error)?;

            let child_cancel = self.base.cancel.child_token();
            let _cancel_guard = child_cancel.clone().drop_guard();
            let timeout_secs = request.timeout_secs.unwrap_or(600).min(1800);
            let engine = Arc::clone(&self.engine);
            let binding = self.binding.clone();
            let run_cancel = child_cancel.clone();
            let handle = tokio::spawn(async move {
                engine
                    .run_bound_turn(child, &spec, binding, run_cancel, None)
                    .await
            });
            let turn_result =
                match tokio::time::timeout(Duration::from_secs(timeout_secs), handle).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(error)) => {
                        return Err(ToolError::Other(format!("child turn panicked: {error}")));
                    }
                    Err(_) => {
                        child_cancel.cancel();
                        return Ok(NestedAgentRunOutcome {
                            handle: child.to_string(),
                            session: child.to_string(),
                            status: "timeout".to_string(),
                            report: String::new(),
                        });
                    }
                };
            if self.base.cancel.is_cancelled() {
                return Ok(NestedAgentRunOutcome {
                    handle: child.to_string(),
                    session: child.to_string(),
                    status: "cancelled".to_string(),
                    report: String::new(),
                });
            }
            if let Err(error) = turn_result {
                if matches!(&error, crate::core::CoreError::Tool(error) if matches!(&**error, ToolError::Overloaded(_)))
                {
                    self.overloaded.store(true, Ordering::Relaxed);
                    return Err(core_error(error));
                }
                return Ok(NestedAgentRunOutcome {
                    handle: child.to_string(),
                    session: child.to_string(),
                    status: "failed".to_string(),
                    report: error.to_string(),
                });
            }
            let projection = self
                .engine
                .read_projection_shared(child)
                .await
                .map_err(core_error)?;
            let last_assistant = projection
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::Assistant);
            let mut report = String::new();
            let mut status = "done";
            if let Some(message) = last_assistant {
                for part in &message.parts {
                    if let PartProjection::Text { text, .. } = part {
                        report.push_str(text);
                    }
                }
                if let Some(error) = &message.error {
                    status = "failed";
                    if report.is_empty() {
                        report = error.message.clone();
                    }
                } else if matches!(message.finish, Some(FinishReason::Cancelled)) {
                    status = "cancelled";
                } else if matches!(message.finish, Some(FinishReason::Error)) {
                    status = "failed";
                }
            }
            Ok(NestedAgentRunOutcome {
                handle: child.to_string(),
                session: child.to_string(),
                status: status.to_string(),
                report,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use hya_native_v3_wire::domain::ToolName;
    use hya_provider::ProviderRouter;
    use hya_provider_test_support::{FakeProvider, FakeStep};
    use hya_store::SessionStore;
    use hya_tool::effects::{EffectClass, Exclusivity, ToolCallEffects};
    use hya_tool::{PermissionPlane, PermissionRules, Tool, ToolRegistry};
    use serde_json::json;
    use tokio::sync::Notify;

    struct DummyTaskTool;

    #[async_trait::async_trait]
    impl Tool for DummyTaskTool {
        fn name(&self) -> &str {
            "task"
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new("task"),
                description: "dummy task tool".to_string(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
            }
        }

        async fn execute(&self, _ctx: &ToolCtx, _input: Value) -> Result<Value, ToolError> {
            Ok(json!({}))
        }
    }

    async fn nested_fixture(
        dir: &std::path::Path,
        tools: ToolRegistry,
        permission: PermissionPlane,
        provider: FakeProvider,
    ) -> TurnNestedTools {
        let store = SessionStore::connect_memory().await.unwrap();
        let router = Arc::new(ProviderRouter::new().with(Arc::new(provider)));
        let runtime = crate::engine::test_support::runtime(tools);
        let engine = Arc::new(SessionEngine::new(
            store,
            router,
            Arc::clone(&runtime),
            permission.clone(),
            crate::engine::EventBus::default(),
        ));
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: AgentName::new("hya-main"),
                model: ModelRef::new("fake"),
                workdir: dir.display().to_string(),
                project: None,
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        let binding = runtime.bind_turn(dir).unwrap();
        let policy = engine
            .agent_resource_policy_for_binding(&binding, "hya-main")
            .unwrap();
        let resources = binding.compile_agent_resources(&policy).unwrap();
        TurnNestedTools {
            engine: Arc::clone(&engine),
            binding,
            resources,
            agent: AgentName::new("hya-main"),
            session,
            depth: 0,
            overloaded: Arc::default(),
            leaf: std::sync::Weak::new(),
            message: MessageId::new(),
            actor_claim: None,
            external_dirs: Arc::from([]),
            workspace: super::super::roots::SessionWorkspace {
                roots: vec![dir.to_owned()],
                grant_scope: hya_tool::GrantScope::Session(session),
            },
            activation_hooks: None,
            before_hooks: None,
            after_hooks: None,
            hook_grants: TurnHookGrants::default(),
            shell_jobs: TaskTracker::new(),
            parent_reservation: Default::default(),
            caller: "code-mode__run".to_string(),
            stamps: Arc::new(Mutex::new(BTreeMap::new())),
            base: ToolCtx::new(
                dir.to_owned(),
                permission,
                tokio_util::sync::CancellationToken::new(),
            ),
            visibility: crate::engine::hooks::ToolVisibilityOutcome::Preserve,
        }
    }

    struct BlockingTool {
        first_entered: Notify,
        second_entered: Notify,
        release_first: Notify,
    }

    #[async_trait::async_trait]
    impl Tool for BlockingTool {
        fn name(&self) -> &str {
            "probe_effects"
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new(self.name()),
                description: "probe nested tool execution".into(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
            }
        }

        async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
            if input["write"] == true {
                std::fs::write(
                    ctx.workdir.join(input["path"].as_str().unwrap()),
                    b"updated",
                )?;
            }
            if input["first"] == true {
                self.first_entered.notify_one();
                self.release_first.notified().await;
            } else {
                self.second_entered.notify_one();
            }
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn nested_dispatch_serializes_inode_aliases_and_admits_disjoint_reads() {
        use hya_tool::{Mode, ResolvedTool, Rule};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real"), "data").unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("alias")).unwrap();
        let probe = Arc::new(BlockingTool {
            first_entered: Notify::new(),
            second_entered: Notify::new(),
            release_first: Notify::new(),
        });
        let tools = ToolRegistry::default();
        tools
            .register_resolved(
                ResolvedTool::new(probe.clone(), ToolPermission::ReadOnly).with_effects(Arc::new(
                    |input, workdir| {
                        let write = input["write"] == true;
                        let class = if write {
                            EffectClass::WorkspaceWrite
                        } else {
                            EffectClass::ReadOnly
                        };
                        ToolCallEffects::new(class, Exclusivity::Concurrent).with_path(
                            workdir,
                            input["path"].as_str(),
                            !write,
                            write,
                        )
                    },
                )),
                &[],
                None,
            )
            .unwrap();
        let permission = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
            Action::custom("tool"),
            "*",
            Mode::Allow,
        )]))
        .0;
        let nested = nested_fixture(
            dir.path(),
            tools,
            permission,
            FakeProvider::scripted(vec![]),
        )
        .await;
        let run_pair = |write, second_path| {
            let nested = &nested;
            let probe = &probe;
            async move {
                let first = nested.call(
                    "probe_effects",
                    json!({"first":true,"write":write,"path":"real"}),
                );
                let second = async {
                    probe.first_entered.notified().await;
                    nested
                        .call("probe_effects", json!({"write":write,"path":second_path}))
                        .await
                };
                let observe = async {
                    let admission = if write {
                        Duration::from_millis(100)
                    } else {
                        Duration::from_secs(2)
                    };
                    let overlapped =
                        tokio::time::timeout(admission, probe.second_entered.notified())
                            .await
                            .is_ok();
                    probe.release_first.notify_one();
                    assert_eq!(overlapped, !write);
                };
                let (first, second, ()) = tokio::join!(first, second, observe);
                first.unwrap();
                second.unwrap();
                if write {
                    probe.second_entered.notified().await;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            run_pair(true, "alias").await;
            run_pair(false, "other").await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_agent_blocks_private_agents_for_all_scope_callers() {
        let provider = FakeProvider::scripted(vec![
            FakeStep::Text("CHILD_OK".into()),
            FakeStep::Finish(FinishReason::Stop),
        ]);
        let tools = ToolRegistry::default();
        tools
            .register_with_permission(Arc::new(DummyTaskTool), ToolPermission::Task)
            .unwrap();
        let permission = PermissionPlane::new(PermissionRules::new(vec![hya_tool::Rule {
            action: Action::Task,
            resource_pattern: "*".to_string(),
            mode: hya_tool::Mode::Allow,
        }]))
        .0;
        let dir = tempfile::tempdir().unwrap();
        let nested = nested_fixture(dir.path(), tools, permission, provider).await;

        // `hya-main` has `CallerScope::All`, so private system agent `hya-title` must be refused.
        let denied = nested
            .run_agent(NestedAgentRunRequest {
                agent: "hya-title".to_string(),
                prompt: "should be refused".to_string(),
                description: None,
                model: None,
                effort: None,
                timeout_secs: None,
            })
            .await
            .expect_err("CallerScope::All must not spawn private agent via nested run_agent");
        assert!(
            denied.to_string().contains("hya-title"),
            "unexpected error: {denied}"
        );

        // Ordinary non-private agent still runs cleanly.
        let allowed = nested
            .run_agent(NestedAgentRunRequest {
                agent: "hya-main".to_string(),
                prompt: "say hello".to_string(),
                description: Some("hello".into()),
                model: None,
                effort: None,
                timeout_secs: None,
            })
            .await
            .expect("non-private agent should run");
        assert_eq!(allowed.status, "done");
        assert_eq!(allowed.report, "CHILD_OK");
    }
}
