//! One tool call of a turn, for its harness's `ToolGate`: hooks,
//! permissions, tool context, file snapshots, output capping, and steer
//! notices around the call.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hya_proto::{ActorClaim, Event, MessageId, SessionId, ToolCallId, ToolName, ToolSchema};
use hya_tool::{AgentDef, ToolCtx, ToolError};
use tokio::sync::Mutex;

use super::super::file_snapshot::{FileCapture, observation};
use super::super::roots::SessionWorkspace;
use super::super::tool_error::{tool_error_message_value, tool_error_value};
use super::super::{AgentSpec, SessionEngine, authorize_tool_call};
use super::bash_artifact::BashArtifactGuard;
use super::messages::hidden_behind;
use crate::TurnBinding;
use crate::error::CoreError;
use crate::hooks::{
    HookChain, HookPoint, NativeToolAfterInput, NativeToolBeforeInput, NativeToolBeforeOutcome,
    NativeToolResult, activation_hook_for,
};
use crate::kernel::ToolCall;
use crate::runtime_registry::CompiledResourceView;
use crate::store_bridge::{SessionStoreExt as _, ToolResultBatch};

/// One round's tool calls.
pub(super) struct TurnToolGate<'a> {
    pub(super) engine: &'a SessionEngine,
    pub(super) session: SessionId,
    pub(super) message: MessageId,
    pub(super) binding: &'a TurnBinding,
    pub(super) resources: &'a Arc<CompiledResourceView>,
    pub(super) agents: &'a Arc<[AgentDef]>,
    pub(super) agent: &'a AgentSpec,
    pub(super) external_dirs: &'a [PathBuf],
    pub(super) workspace: &'a SessionWorkspace,
    pub(super) actor_claim: Option<&'a ActorClaim>,
    pub(super) guidance: &'a Option<Arc<str>>,
    pub(super) cancel: &'a tokio_util::sync::CancellationToken,
    pub(super) state: &'a mut ToolState,
    /// Engine handle for nested tool calls, cloned once per turn on first use.
    pub(super) nested_engine: &'a mut Option<Arc<SessionEngine>>,
    pub(super) parent_session: Option<SessionId>,
    /// Tool schemas the round's request offered.
    pub(super) offered: &'a [ToolSchema],
    /// Parent links between the session and its tree root.
    pub(super) depth: u32,
    /// The user issued this call themself: its permission plane approves
    /// it as theirs ([`hya_tool::PermissionPlane::approving_own_call`]).
    pub(super) own_call: bool,
}

#[derive(Default)]
pub(super) struct ToolState {
    pub(super) done: bool,
    pub(super) overloaded: bool,
    /// No `tool.execute.after` notices until the round ends.
    pub(super) defer_notices: bool,
}

impl TurnToolGate<'_> {
    /// Run `tc` and record its outcome; returns `(succeeded, error_message)`.
    /// An `Err` ends the turn.
    pub(super) async fn call(
        &mut self,
        mut tc: ToolCall,
    ) -> Result<(bool, Option<String>), CoreError> {
        let &mut Self {
            engine,
            session,
            message,
            binding,
            resources,
            agents,
            agent: live_agent,
            external_dirs,
            workspace,
            actor_claim,
            guidance,
            cancel,
            ref mut state,
            ref mut nested_engine,
            parent_session,
            offered,
            depth,
            own_call,
        } = self;
        engine.validate_actor_claim(actor_claim).await?;
        let activation_hooks = activation_hook_for(session);
        let hook_context = ToolHookContext {
            session,
            message,
            call: tc.call,
            tool: &tc.name,
        };
        let tool_hooks = engine.active_hook_dispatcher(session);
        let has_before_hooks = tool_hooks
            .as_ref()
            .is_some_and(|hooks| hooks.handles(HookPoint::ToolExecuteBefore));
        let has_after_hooks = tool_hooks
            .as_ref()
            .is_some_and(|hooks| hooks.handles(HookPoint::ToolExecuteAfter));
        if has_before_hooks && let Some(hooks) = &tool_hooks {
            let input = apply_tool_execute_before_hooks(
                hooks,
                &hook_context,
                std::mem::take(&mut tc.input),
            )
            .await;
            if activation_hooks
                .as_ref()
                .is_some_and(|hooks| !hooks.is_healthy())
            {
                return Err(CoreError::Cancelled);
            }
            match input {
                Ok(input) => tc.input = input,
                Err(reason) => {
                    let message_text = format!("blocked by plugin: {reason}");
                    let value = tool_error_message_value("blocked", &message_text);
                    engine
                        .emit_for_actor(
                            actor_claim,
                            session,
                            tc.error_event(session, message, message_text.clone(), Some(value)),
                        )
                        .await?;
                    return Ok((false, Some(message_text)));
                }
            }
        }
        if own_call {
            let envelopes = engine
                .store
                .commit_durable(
                    actor_claim,
                    session,
                    vec![Event::ToolCallRequested {
                        session,
                        message,
                        part: tc.part,
                        call: tc.call,
                        name: ToolName::new(tc.name.as_str()),
                        input: tc.input.clone(),
                        provider_data: None,
                    }],
                )
                .await?;
            engine.emit_committed(envelopes).await;
        }
        let input_for_after = has_after_hooks.then(|| tc.input.clone());
        let started = std::time::Instant::now();
        let mut file_capture = FileCapture::default();
        let nested_stamps = Arc::new(Mutex::new(BTreeMap::new()));
        // The model's offer does not bind the user's own call.
        let behind = if own_call {
            None
        } else {
            hidden_behind(offered, engine.exclusive_tool.as_deref(), tc.name.as_str())
        };
        let mut ends_turn = false;
        let nested_overload = Arc::new(AtomicBool::new(false));
        let mut notices = hya_tool::Notices::Allowed;
        let collect_tool = async {
            Ok::<_, CoreError>(match (behind, resources.resolve_tool(&tc.name)) {
                (Some(exclusive), Some(_)) => (
                    Err(ToolError::Other(format!(
                        "`{}` is not offered here: call it from a `{exclusive}` program",
                        tc.name
                    ))),
                    hya_tool::ToolResultPolicy::Default,
                ),
                (_, Some(resolved)) => {
                    let result_policy = resolved.tool.result_policy();
                    let mut permission = None;
                    let authorized =
                        match engine.stream_governor.check_leaf(&resolved, session, depth) {
                            Err(error) => Err(error),
                            Ok(()) => {
                                let perm_t = hya_proto::bench::phase::start();
                                let live = engine
                                    .tool_call_permission(
                                        binding,
                                        session,
                                        &live_agent.name,
                                        external_dirs,
                                        workspace,
                                        activation_hooks.as_ref(),
                                    )
                                    .await?;
                                let authorized = authorize_tool_call(
                                    &resolved, &tc.input, &live, message, tc.call, own_call,
                                )
                                .await;
                                hya_proto::bench::phase::end(
                                    hya_proto::bench::phase::PERMISSION,
                                    perm_t,
                                );
                                permission = Some(live);
                                authorized
                            }
                        };
                    let admitted = authorized.and_then(|(authorized, generation)| {
                        engine
                            .stream_governor
                            .leaf(&resolved, session, depth)
                            .map(|permit| (authorized, generation, permit))
                    });
                    let result = match admitted {
                        Ok((authorized, mut generation, permit)) => {
                            let permission = permission
                                .unwrap_or_else(|| unreachable!("permission built when admitted"));
                            let mut extensions =
                                hya_tool::ExtensionPlanes::new().with(agents.clone());
                            if let Some(parent) = parent_session {
                                extensions.insert(hya_tool::ParentSession(parent));
                            }
                            if !engine.post_write.is_empty() {
                                extensions.insert(engine.post_write.clone());
                            }
                            let mut ctx = ToolCtx {
                                workdir: binding.workdir().to_path_buf(),
                                roots: workspace.roots.clone(),
                                cancel: cancel.clone(),
                                session: Some(session),
                                operation: hya_tool::ToolOperation::from_tool_call(tc.call)
                                    .with_actor_claim(actor_claim.copied()),
                                permission: authorized,
                                interaction: engine.interaction.for_session(session),
                                skills: resources.skill_plane(),
                                artifacts: engine.artifacts,
                                schemas: engine.schemas.clone(),
                                nested: hya_tool::NestedToolPlane::disconnected(),
                                extensions,
                                guidance: guidance.clone(),
                            };
                            let visibility = if own_call {
                                crate::hooks::ToolVisibilityOutcome::Preserve
                            } else {
                                engine
                                    .tool_visibility_outcome(
                                        session,
                                        Some(&live_agent.name),
                                        resources,
                                        depth,
                                    )
                                    .await
                            };
                            let leaf = Arc::new(std::sync::Mutex::new(permit));
                            let nested = super::super::nested_tools::TurnNestedTools {
                                engine: Arc::clone(
                                    nested_engine.get_or_insert_with(|| Arc::new(engine.clone())),
                                ),
                                binding: binding.clone(),
                                resources: Arc::clone(resources),
                                agent: live_agent.name.clone(),
                                session,
                                depth,
                                overloaded: nested_overload.clone(),
                                leaf: Arc::downgrade(&leaf),
                                message,
                                actor_claim: actor_claim.copied(),
                                external_dirs: external_dirs.into(),
                                workspace: workspace.clone(),
                                activation_hooks: activation_hooks.clone(),
                                caller: resolved.tool.name().to_string(),
                                stamps: Arc::clone(&nested_stamps),
                                base: ctx.clone(),
                                visibility,
                            };
                            ctx.nested = hya_tool::NestedToolPlane::new(Arc::new(nested));
                            // Permission and plugin hooks can await. Recheck at the
                            // actual dispatch boundary so takeover cannot turn a
                            // previously valid resident into an unfenced launch.
                            engine.validate_actor_claim(actor_claim).await?;
                            let cap_t = hya_proto::bench::phase::start();
                            file_capture = Box::pin(FileCapture::full(
                                resolved.tool.name(),
                                &tc.input,
                                binding.workdir(),
                            ))
                            .await;
                            hya_proto::bench::phase::end(
                                hya_proto::bench::phase::FILE_CAPTURE,
                                cap_t,
                            );
                            let result = loop {
                                engine.validate_actor_claim(actor_claim).await?;
                                let result = permission
                                    .dispatch(generation, async {
                                        let exec_t = hya_proto::bench::phase::start();
                                        let result = resolved
                                            .tool
                                            .execute(&ctx, std::mem::take(&mut tc.input))
                                            .await;
                                        hya_proto::bench::phase::end(
                                            hya_proto::bench::phase::EXECUTE,
                                            exec_t,
                                        );
                                        result
                                    })
                                    .await;
                                if let Some(result) = result {
                                    break result;
                                }
                                match authorize_tool_call(
                                    &resolved,
                                    &tc.input,
                                    &permission,
                                    message,
                                    tc.call,
                                    own_call,
                                )
                                .await
                                {
                                    Ok((authorized, current)) => {
                                        ctx.permission = authorized;
                                        generation = current;
                                    }
                                    Err(error) => {
                                        file_capture = FileCapture::default();
                                        break Err(error);
                                    }
                                }
                            };
                            drop(leaf);
                            ends_turn = result.is_ok() && resolved.tool.ends_turn();
                            if let Ok(output) = &result {
                                notices = resolved.tool.notices(output);
                            }
                            result
                        }
                        Err(error) => Err(error),
                    };
                    (result, result_policy)
                }
                (_, None) => (
                    Err(ToolError::Other(format!("unknown tool: {}", tc.name))),
                    hya_tool::ToolResultPolicy::Default,
                ),
            })
        };
        let (result, result_policy) = tokio::select! {
            biased;
            () = cancel.cancelled() => (Err(ToolError::Cancelled), hya_tool::ToolResultPolicy::Default),
            result = collect_tool => result?,
        };
        state.overloaded |= matches!(&result, Err(ToolError::Overloaded(_)))
            || nested_overload.load(Ordering::Relaxed);
        let mut artifact_guard =
            BashArtifactGuard::capture(tc.name.as_str(), result.as_ref().ok(), binding.workdir());
        let time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        engine.validate_actor_claim(actor_claim).await?;
        let mut staged = Vec::new();
        let mut hooks_unhealthy = false;
        let replacement = if !cancel.is_cancelled()
            && !matches!(&result, Err(ToolError::Cancelled))
            && has_after_hooks
        {
            let preserve_error = matches!(
                &result,
                Err(ToolError::Permission(_) | ToolError::Overloaded(_))
            );
            let mut native = match &result {
                Ok(output) => NativeToolResult::Ok {
                    output: output.clone(),
                    time_ms,
                },
                Err(e) => NativeToolResult::Err {
                    message: e.to_string(),
                },
            };
            let original_native = native.clone();
            let staged_guard = engine.open_staged_events(session);
            native = apply_tool_execute_after_hooks(
                tool_hooks.as_deref().unwrap_or(&HookChain::default()),
                &hook_context,
                input_for_after.unwrap_or_default(),
                native,
                // The user's own call has no model round to read a notice in.
                !(own_call
                    || ends_turn
                    || notices != hya_tool::Notices::Allowed
                    || state.done
                    || state.defer_notices),
            )
            .await;
            staged = staged_guard.take();
            hooks_unhealthy = activation_hooks
                .as_ref()
                .is_some_and(|hooks| !hooks.is_healthy());
            (!preserve_error && native != original_native).then(|| match native {
                NativeToolResult::Ok { output, .. } => Ok(output),
                NativeToolResult::Err { message } => Err(ToolError::Other(message)),
            })
        } else {
            None
        };
        // Stamp after the after-hooks so a file they rewrote (a formatter) is
        // the tool's own change, not an external one; the capture still sees
        // the tool's own result.
        let cap_t = hya_proto::bench::phase::start();
        let (blobs, changed, stamps) = Box::pin(file_capture.finish(
            &engine.store,
            session,
            message,
            tc.call,
            result.as_ref().ok(),
            (&engine.workspace_watches, binding.workdir()),
        ))
        .await?;
        hya_proto::bench::phase::end(hya_proto::bench::phase::FILE_CAPTURE, cap_t);
        let mut events: Vec<_> = changed.into_iter().collect();
        let replaced = replacement.is_some();
        let mut result = replacement.unwrap_or(result);
        if hooks_unhealthy {
            if !events.is_empty() {
                engine
                    .emit_tool_result_with_staged(
                        actor_claim,
                        session,
                        ToolResultBatch {
                            blobs,
                            events,
                            staged: Vec::new(),
                        },
                    )
                    .await?;
            }
            return Err(CoreError::Cancelled);
        }
        if let Ok(output) = &mut result {
            artifact_guard.remove_unowned_path(output);
        }
        let mut stamps_by_path = std::mem::take(&mut *nested_stamps.lock().await);
        stamps_by_path.extend(stamps.into_iter().map(|file| (file.path.clone(), file)));
        // A result that withheld notices but does not reach the model as the
        // tool returned it leaves what it showed pending: what was staged
        // with it (an acknowledgement) is dropped, and the round's later
        // results get no notice of it either.
        let withheld = notices != hya_tool::Notices::Allowed;
        if withheld && replaced {
            staged.clear();
        }
        state.defer_notices |= notices == hya_tool::Notices::NotInRound || (withheld && replaced);
        // Cap every tool after hooks, before durable publication. User-issued
        // shell turns cap in place without spilling to the artifact store.
        let result = result.map(|output| {
            if own_call {
                hya_core::output_cap::cap_tool_output_with_policy(output, result_policy)
            } else {
                hya_core::output_cap::cap_tool_output_spilling(
                    output,
                    result_policy,
                    &engine.artifacts.store(binding.workdir()),
                    tc.name.as_str(),
                )
            }
        });
        let retains_artifact = result
            .as_ref()
            .is_ok_and(|output| artifact_guard.retained_by(output));
        let cleanup_error = if retains_artifact {
            None
        } else {
            artifact_guard.discard().err()
        };
        let tool_succeeded = result.is_ok() && cleanup_error.is_none();
        let error_text = result.as_ref().err().map(ToString::to_string);
        state.done |= ends_turn && tool_succeeded;
        let event = match (cleanup_error.as_ref(), result) {
            (Some(error), _) => {
                let value = match error {
                    CoreError::Tool(error) => Some(tool_error_value(error)),
                    _ => None,
                };
                tc.error_event(session, message, error.to_string(), value)
            }
            (None, Ok(mut output)) => {
                // Deadline notices ride the same result tail; after-hooks
                // appended theirs during `apply_tool_execute_after_hooks`.
                if !state.done
                    && let Some(deadline) = hya_tool::deadline::current()
                {
                    if let Some(stage) = deadline.take_notice(session) {
                        let delivery = super::hooks::delivery_tool(resources, offered);
                        let notice = deadline.notice(stage, delivery);
                        append_steer_notice(&mut output, &format!("\n\n{notice}"));
                    } else if let Some(clock) = deadline.take_clock(session) {
                        append_steer_notice(&mut output, &format!("\n\n{clock}"));
                    }
                }
                tc.result_event(session, message, output, time_ms)
            }
            (None, Err(error)) => tc.error_event(
                session,
                message,
                error.to_string(),
                Some(tool_error_value(&error)),
            ),
        };
        // Staged events commit only with a successful result; dropped ones
        // take their callbacks with them.
        let (extra, callbacks): (Vec<_>, Vec<_>) = if tool_succeeded {
            staged
                .into_iter()
                .map(|staged| (staged.event, staged.on_commit))
                .unzip()
        } else {
            (Vec::new(), Vec::new())
        };
        events.push(event);
        events.extend(observation(
            session,
            false,
            stamps_by_path.into_values().collect(),
        ));
        let emit_t = hya_proto::bench::phase::start();
        engine
            .emit_tool_result_with_staged(
                actor_claim,
                session,
                ToolResultBatch {
                    blobs,
                    events,
                    staged: extra,
                },
            )
            .await?;
        hya_proto::bench::phase::end(hya_proto::bench::phase::EMIT_RESULT, emit_t);
        callbacks
            .into_iter()
            .flatten()
            .for_each(|on_commit| on_commit());
        if retains_artifact {
            artifact_guard.disarm();
        }
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok((tool_succeeded, error_text))
    }
}

struct ToolHookContext<'a> {
    session: SessionId,
    message: MessageId,
    call: ToolCallId,
    tool: &'a str,
}

async fn apply_tool_execute_before_hooks(
    hooks: &HookChain,
    context: &ToolHookContext<'_>,
    input: serde_json::Value,
) -> Result<serde_json::Value, String> {
    match hooks
        .tool_execute_before(NativeToolBeforeInput {
            session: context.session,
            message: context.message,
            call: context.call,
            tool: context.tool.to_string(),
            input,
        })
        .await
    {
        NativeToolBeforeOutcome::Continue { input } => Ok(input),
        NativeToolBeforeOutcome::Veto { reason } => Err(reason),
    }
}

async fn apply_tool_execute_after_hooks(
    hooks: &HookChain,
    context: &ToolHookContext<'_>,
    input: serde_json::Value,
    result: NativeToolResult,
    notices: bool,
) -> NativeToolResult {
    hooks
        .tool_execute_after(NativeToolAfterInput {
            session: context.session,
            message: context.message,
            call: context.call,
            tool: context.tool.to_string(),
            input,
            result,
            notices,
        })
        .await
}

/// Splice a steer notice into a tool result's model-facing text.
fn append_steer_notice(output: &mut serde_json::Value, notice: &str) {
    let serde_json::Value::Object(object) = output else {
        *output = serde_json::json!({
            "result": std::mem::take(output),
            "steer": notice.trim_start(),
        });
        return;
    };
    let (key, updated) = match (object.get("output"), object.get("steer")) {
        (Some(serde_json::Value::String(text)), _) => ("output", format!("{text}{notice}")),
        (_, Some(serde_json::Value::String(text))) => ("steer", format!("{text}{notice}")),
        _ => ("steer", notice.trim_start().to_string()),
    };
    object.insert(key.to_string(), serde_json::Value::String(updated));
}

#[cfg(test)]
#[path = "tool_gate_tests.rs"]
mod tests;
