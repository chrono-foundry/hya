//! The plugin host as one [`NativeHook`] chain entry: converts the ABI hook
//! payloads to wire frames, folds each interception hook through plugins in
//! load order, and applies fixed failure behavior (guards fail safe,
//! enrichment fails open).

use crate::engine::{HookPoint, NativeHook};
use crate::tool::host_runtime::{
    HostError, NativeCommandBeforeInput, NativeCommandBeforeOutcome, NativeCompactionAfterInput,
    NativeCompactionBeforeInput, NativeCompactionDecision, NativeCompactionTrigger,
    NativeMessageUserBeforeInput, NativeModelFallbackInput, NativePermissionApproveInput,
    NativeSessionLifecycleInput, NativeTextCompleteInput, NativeToolAfterInput,
    NativeToolAfterOutcome, NativeToolBeforeInput, NativeToolBeforeOutcome, NativeToolResult,
};
use crate::tool::{Action, Decision, Resource};
use hya_native_v3_wire::domain::{Envelope, ModelRef, SessionId};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;

use crate::engine::hooks::{
    BeforeHookOutcome, ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsScope,
    ChatParamsState, HookChain, HookEntry, HookMode, HostHook, HostToolHook,
};
use crate::plugin::PreparedPlugin;
use crate::plugin::messages::ChatParamsScope as WireScope;
use crate::plugin::messages::{
    ChatParamsOutcomeWire, ChatParamsParams, CommandBeforeOutcomeWire, CommandExecuteBeforeParams,
    CompactionAfterParams, CompactionBeforeOutcomeWire, CompactionBeforeParams, HookId, HookName,
    MessageUserBeforeOutcomeWire, MessageUserBeforeParams, ModelFailureClassWire,
    ModelFallbackErrorWire, ModelFallbackOutcomeWire, ModelFallbackParams, PermissionApproveParams,
    SessionLifecycleParams, TextCompleteOutcomeWire, TextCompleteParams, ToolAfterOutcomeWire,
    ToolBeforeOutcomeWire, WireCompletionRequest, WireToolResult,
};
use crate::provider::ReasoningEffort;

use super::PluginHostAdapter;
use futures::future::BoxFuture;

const GUARD_FAILED_SAFE: &str = "guard failed safe";

impl PluginHostAdapter {
    /// Core points and declared points the plugins registered, in load order.
    pub(super) fn registered_points(plugins: &[PreparedPlugin]) -> (Vec<HookPoint>, Vec<String>) {
        let mut points = Vec::new();
        let mut declared = Vec::new();
        for id in plugins.iter().flat_map(|plugin| plugin.hook_ids()) {
            match id {
                HookId::Core(name) => {
                    if let Some(point) = HookPoint::from_name(name.as_str())
                        && !points.contains(&point)
                    {
                        points.push(point);
                    }
                }
                HookId::Declared(name) => {
                    if !declared.contains(name) {
                        declared.push(name.clone());
                    }
                }
            }
        }
        (points, declared)
    }

    pub(super) fn registered_tool_hooks(plugins: &[PreparedPlugin]) -> Arc<[HostToolHook]> {
        plugins
            .iter()
            .flat_map(|plugin| {
                plugin
                    .contributions()
                    .hooks
                    .iter()
                    .filter_map(|registration| {
                        // Registrations were validated at load; skip anything else.
                        let matcher = registration.tool_matcher().ok()??;
                        let point = HookPoint::from_name(registration.name.as_str())?;
                        let report_notices = matcher.uses_notices();
                        let hook = HostToolHook::new(
                            point,
                            matcher,
                            registration.mode.unwrap_or_default(),
                            Arc::new(PluginToolHook {
                                conn: plugin.clone(),
                                matcher: registration.matcher.clone(),
                                registration_id: registration.registration_id.clone(),
                                observe: registration.mode == Some(HookMode::Observe),
                                report_notices,
                            }),
                        );
                        let hook = if point == HookPoint::ToolExecuteAfter
                            && registration.parallel != Some(true)
                        {
                            hook.ordered_completion()
                        } else {
                            hook
                        };
                        Some(if registration.cache_grants == Some(true) {
                            hook.caching_grants()
                        } else {
                            hook
                        })
                    })
            })
            .collect()
    }

    fn tool_hook_chain(&self) -> HookChain {
        HookChain::new(vec![
            HookEntry::new(Arc::new(self.clone())).with_tool_hooks(self.tool_hooks.clone()),
        ])
    }
}

struct PluginToolHook {
    conn: PreparedPlugin,
    matcher: Option<String>,
    registration_id: Option<String>,
    observe: bool,
    report_notices: bool,
}

#[derive(Serialize)]
struct MatchedParams<'a, T> {
    #[serde(flatten)]
    payload: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    matcher: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    registration_id: Option<&'a str>,
}

#[derive(Serialize)]
struct ToolAfterParams<'a> {
    session: SessionId,
    message: hya_native_v3_wire::domain::MessageId,
    call: hya_native_v3_wire::domain::ToolCallId,
    tool: &'a str,
    input: &'a Value,
    result: ToolResultRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notices: Option<bool>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ToolResultRef<'a> {
    Ok { output: &'a Value, time_ms: u64 },
    Err { message: &'a str },
}

impl HostHook for PluginToolHook {
    fn id(&self) -> &str {
        self.conn.id()
    }

    fn track_observation(
        &self,
    ) -> std::ops::ControlFlow<(), Option<tokio_util::task::task_tracker::TaskTrackerToken>> {
        match self.conn.track_observation() {
            Some(token) => std::ops::ControlFlow::Continue(Some(token)),
            None => std::ops::ControlFlow::Break(()),
        }
    }

    fn before<'a>(
        &'a self,
        input: Arc<NativeToolBeforeInput>,
    ) -> BoxFuture<'a, Result<BeforeHookOutcome, HostError>> {
        Box::pin(async move {
            let params = MatchedParams {
                payload: input.as_ref(),
                matcher: self.matcher.as_deref(),
                registration_id: self.registration_id.as_deref(),
            };
            if self.observe {
                self.conn
                    .observe_hook(HookName::ToolExecuteBefore, params)
                    .await
                    .map_err(HostError::Unavailable)?;
                return Ok(BeforeHookOutcome::Continue);
            }
            Ok(
                match self
                    .conn
                    .call_hook::<_, ToolBeforeOutcomeWire>(HookName::ToolExecuteBefore, params)
                    .await
                {
                    Ok(ToolBeforeOutcomeWire::Continue { input: next }) if next == input.input => {
                        BeforeHookOutcome::Continue
                    }
                    Ok(ToolBeforeOutcomeWire::Continue { input }) => {
                        BeforeHookOutcome::Rewrite(input)
                    }
                    Ok(ToolBeforeOutcomeWire::Veto { reason }) => BeforeHookOutcome::Veto(reason),
                    Ok(ToolBeforeOutcomeWire::Grant { directory }) => BeforeHookOutcome::Grant {
                        directory: directory.map(Into::into),
                    },
                    Err(failed) => BeforeHookOutcome::Veto(if self.conn.is_activation() {
                        format!("{GUARD_FAILED_SAFE}: {failed}")
                    } else {
                        format!("{GUARD_FAILED_SAFE}: {} ({failed})", self.conn.id())
                    }),
                },
            )
        })
    }

    fn after<'a>(
        &'a self,
        input: Arc<NativeToolAfterInput>,
    ) -> BoxFuture<'a, Result<Option<NativeToolResult>, HostError>> {
        Box::pin(async move {
            let payload = ToolAfterParams {
                session: input.session,
                message: input.message,
                call: input.call,
                tool: &input.tool,
                input: &input.input,
                notices: self.report_notices.then_some(input.notices),
                result: match &input.result {
                    NativeToolResult::Ok { output, time_ms } => ToolResultRef::Ok {
                        output,
                        time_ms: *time_ms,
                    },
                    NativeToolResult::Err { message } => ToolResultRef::Err { message },
                },
            };
            let params = MatchedParams {
                payload: &payload,
                matcher: self.matcher.as_deref(),
                registration_id: self.registration_id.as_deref(),
            };
            if self.observe {
                self.conn
                    .observe_hook(HookName::ToolExecuteAfter, params)
                    .await
                    .map_err(HostError::Unavailable)?;
                return Ok(None);
            }
            Ok(enrich(&self.conn, HookName::ToolExecuteAfter, &params)
                .await
                .map(|ToolAfterOutcomeWire::Continue { result }| match result {
                    WireToolResult::Ok { output, time_ms } => {
                        NativeToolResult::Ok { output, time_ms }
                    }
                    WireToolResult::Err { message } => NativeToolResult::Err { message },
                }))
        })
    }
}

impl NativeHook for PluginHostAdapter {
    fn id(&self) -> &str {
        "plugin-host"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn declared_points(&self) -> &[String] {
        &self.declared
    }

    fn is_healthy(&self) -> bool {
        self.host.is_healthy()
    }

    fn on_event(&self, envelope: &Envelope) {
        self.host.fan_out_event(envelope);
    }

    fn permission_identity(&self) -> Option<[u8; 32]> {
        self.host.permission_semantic_identity_v1()
    }

    fn permission_ask<'a>(
        &'a self,
        session: Option<SessionId>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Result<Option<Decision>, HostError>> {
        Box::pin(async move { Ok(self.host.permission_ask(session, action, resource).await) })
    }

    fn permission_approve<'a>(
        &'a self,
        input: NativePermissionApproveInput,
    ) -> BoxFuture<'a, Result<Option<Decision>, HostError>> {
        Box::pin(async move {
            Ok(self
                .host
                .permission_approve(PermissionApproveParams {
                    session: input.session,
                    root_session: input.root_session,
                    agent: input.agent,
                    mode: input.mode,
                    action: input.action,
                    resource: (&input.resource).into(),
                })
                .await)
        })
    }

    fn command_execute_before<'a>(
        &'a self,
        input: NativeCommandBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCommandBeforeOutcome, HostError>> {
        Box::pin(async move {
            let mut text = input.text;
            for conn in self.with_hook(HookName::CommandExecuteBefore) {
                let params = CommandExecuteBeforeParams {
                    session: input.session,
                    command: input.command.clone(),
                    arguments: input.arguments.clone(),
                    text: text.clone(),
                };
                if let Some(CommandBeforeOutcomeWire::Continue { text: next }) =
                    enrich(conn, HookName::CommandExecuteBefore, &params).await
                {
                    text = next;
                }
            }
            Ok(NativeCommandBeforeOutcome::Continue { text })
        })
    }

    fn text_complete<'a>(
        &'a self,
        input: NativeTextCompleteInput,
    ) -> BoxFuture<'a, Result<String, HostError>> {
        Box::pin(async move {
            let mut text = input.text;
            for conn in self.with_hook(HookName::TextComplete) {
                let params = TextCompleteParams {
                    session: input.session,
                    message: input.message,
                    part: input.part,
                    text: text.clone(),
                };
                if let Some(TextCompleteOutcomeWire::Continue { text: next }) =
                    enrich(conn, HookName::TextComplete, &params).await
                {
                    text = next;
                }
            }
            Ok(text)
        })
    }

    fn message_user_before<'a>(
        &'a self,
        input: NativeMessageUserBeforeInput,
    ) -> BoxFuture<'a, Result<String, HostError>> {
        Box::pin(async move {
            let mut text = input.text;
            for conn in self.with_hook(HookName::MessageUserBefore) {
                let params = MessageUserBeforeParams {
                    session: input.session,
                    text: text.clone(),
                };
                if let Some(MessageUserBeforeOutcomeWire::Continue { text: next }) =
                    enrich(conn, HookName::MessageUserBefore, &params).await
                {
                    text = next;
                }
            }
            Ok(text)
        })
    }

    fn tool_execute_before<'a>(
        &'a self,
        input: NativeToolBeforeInput,
    ) -> BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
        Box::pin(async move { Ok(self.tool_hook_chain().tool_execute_before(input).await) })
    }

    fn tool_execute_after<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, HostError>> {
        Box::pin(async move {
            Ok(NativeToolAfterOutcome::Continue {
                result: self.tool_hook_chain().tool_execute_after(input).await,
            })
        })
    }

    fn model_fallback<'a>(
        &'a self,
        input: NativeModelFallbackInput,
    ) -> BoxFuture<'a, Result<Option<ModelRef>, HostError>> {
        Box::pin(async move {
            let class: ModelFailureClassWire =
                serde_json::from_value(Value::String(input.error_class.clone()))
                    .unwrap_or(ModelFailureClassWire::Other);
            let params = ModelFallbackParams {
                session: input.session,
                root_session: input.root_session,
                agent: input.agent,
                message: input.message,
                model: input.model,
                error: ModelFallbackErrorWire {
                    class,
                    message: input.error_message,
                },
                attempt: input.attempt,
                tried: input.tried,
            };
            for conn in self.with_hook(HookName::ModelFallback) {
                match conn
                    .call_hook::<_, ModelFallbackOutcomeWire>(HookName::ModelFallback, &params)
                    .await
                {
                    Ok(ModelFallbackOutcomeWire::Retry { model })
                        if !model.as_str().trim().is_empty() =>
                    {
                        return Ok(Some(model));
                    }
                    Ok(ModelFallbackOutcomeWire::Retry { .. }) => {
                        tracing::warn!(
                            plugin = %conn.id(),
                            hook = HookName::ModelFallback.as_str(),
                            "model.fallback retry named an empty model; treating it as give_up"
                        );
                    }
                    Ok(ModelFallbackOutcomeWire::GiveUp) => {}
                    Err(failed) => {
                        // Fail-open: a broken hook reads as give_up and the next
                        // plugin still gets the consult.
                        tracing::warn!(
                            plugin = %conn.id(),
                            hook = HookName::ModelFallback.as_str(),
                            "model.fallback hook failed; treating it as give_up: {failed}"
                        );
                    }
                }
            }
            Ok(None)
        })
    }

    fn compaction_before<'a>(
        &'a self,
        input: NativeCompactionBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCompactionDecision, HostError>> {
        Box::pin(async move {
            let trigger = match input.trigger {
                NativeCompactionTrigger::Overflow => {
                    crate::plugin::messages::CompactionTriggerWire::Overflow
                }
                NativeCompactionTrigger::Proactive => {
                    crate::plugin::messages::CompactionTriggerWire::Proactive
                }
            };
            for conn in self.with_hook(HookName::CompactionBefore) {
                let params = CompactionBeforeParams {
                    session: input.session,
                    trigger,
                    messages_token_estimate: u64::try_from(input.messages_token_estimate)
                        .unwrap_or(u64::MAX),
                };
                match conn
                    .call_hook::<_, CompactionBeforeOutcomeWire>(
                        HookName::CompactionBefore,
                        &params,
                    )
                    .await
                {
                    Ok(CompactionBeforeOutcomeWire::Proceed) => {}
                    Ok(CompactionBeforeOutcomeWire::Skip { reason }) => {
                        return Ok(NativeCompactionDecision::Skip { reason });
                    }
                    Ok(CompactionBeforeOutcomeWire::Replace { instructions }) => {
                        return Ok(NativeCompactionDecision::Replace { instructions });
                    }
                    Err(failed) => {
                        // Fail-open: compaction guards against context overflow,
                        // so a broken hook must never block it.
                        tracing::warn!(
                            plugin = %conn.id(),
                            hook = HookName::CompactionBefore.as_str(),
                            "compaction.before hook failed; proceeding with built-in compaction: {failed}"
                        );
                    }
                }
            }
            Ok(NativeCompactionDecision::Proceed)
        })
    }

    fn compaction_after<'a>(
        &'a self,
        input: NativeCompactionAfterInput,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let params = CompactionAfterParams {
                session: input.session,
                summary_tokens: u64::try_from(input.summary_tokens).unwrap_or(u64::MAX),
            };
            for conn in self.with_hook(HookName::CompactionAfter) {
                conn.notify_hook(HookName::CompactionAfter, &params).await;
            }
            Ok(())
        })
    }

    fn session_start<'a>(
        &'a self,
        input: NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let params = SessionLifecycleParams {
                session: input.session,
            };
            for conn in self.with_hook(HookName::SessionStart) {
                conn.notify_hook(HookName::SessionStart, &params).await;
            }
            Ok(())
        })
    }

    fn session_end<'a>(
        &'a self,
        input: NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let params = SessionLifecycleParams {
                session: input.session,
            };
            for conn in self.with_hook(HookName::SessionEnd) {
                conn.notify_hook(HookName::SessionEnd, &params).await;
            }
            Ok(())
        })
    }

    /// The first plugin (in load order) that answers wins; a failing plugin
    /// is skipped so a broken provider never decides by itself.
    fn invoke_declared<'a>(
        &'a self,
        point: &'a str,
        input: Value,
    ) -> BoxFuture<'a, Result<Option<Value>, HostError>> {
        Box::pin(async move {
            for conn in self.plugins.iter().filter(|conn| conn.declares(point)) {
                match conn.call_declared(point, input.clone()).await {
                    Ok(Value::Null) => {}
                    Ok(reply) => return Ok(Some(reply)),
                    Err(failed) => {
                        tracing::warn!(
                            plugin = %conn.id(),
                            hook = point,
                            "declared hook failed; trying the next provider: {failed}"
                        );
                    }
                }
            }
            Ok(None)
        })
    }
}

impl ChatParamsHook for PluginHostAdapter {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        context: &'a ChatParamsContext,
        state: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for conn in self.with_hook(HookName::ChatParams) {
                let wire_scope = conn.chat_params_scope();
                let scope = match wire_scope {
                    WireScope::ParamsOnly => ChatParamsScope::ParamsOnly,
                    WireScope::LastMessage => ChatParamsScope::LastMessage,
                    WireScope::FullHistory => ChatParamsScope::FullHistory,
                };
                let request = state.request();
                let params = ChatParamsParams {
                    session: context.session,
                    root_session: Some(context.root_session),
                    agent: context.agent.clone(),
                    message: context.message,
                    scope: wire_scope,
                    request: WireCompletionRequest {
                        model: request.model.clone(),
                        system: request.system.as_deref().map(Cow::Borrowed),
                        messages: scope.messages(&request.messages).map(Cow::Borrowed),
                        tools: scope.tools(&request.tools).map(Cow::Borrowed),
                        temperature: request.temperature,
                        top_p: state.top_p,
                        max_output_tokens: request.max_output_tokens,
                        reasoning_effort: request
                            .reasoning
                            .map(|effort| Cow::Borrowed(effort.as_str())),
                        extra: Cow::Borrowed(&request.headers),
                    },
                };
                let Some(ChatParamsOutcomeWire::Continue { patch }) =
                    enrich(conn, HookName::ChatParams, &params).await
                else {
                    continue;
                };
                if scope == ChatParamsScope::LastMessage
                    && patch
                        .messages
                        .as_ref()
                        .is_some_and(|messages| messages.len() > 1)
                {
                    tracing::warn!(plugin = %conn.id(), "chat.params patch exceeds declared scope");
                    continue;
                }
                let reasoning = match patch.reasoning_effort {
                    Some(Some(label)) => {
                        let Some(effort) = ReasoningEffort::parse(&label) else {
                            tracing::warn!(plugin = %conn.id(), %label, "invalid chat.params reasoning_effort");
                            continue;
                        };
                        Some(Some(effort))
                    }
                    Some(None) => Some(None),
                    None => None,
                };
                state.patch_scalars(ChatParamsScalarPatch {
                    model: patch.model,
                    system: patch.system,
                    temperature: patch.temperature,
                    top_p: patch.top_p,
                    max_output_tokens: patch.max_output_tokens,
                    reasoning,
                    headers: patch.extra,
                });
                if let Some(messages) = patch.messages {
                    state.replace_messages(scope, messages);
                }
                if scope == ChatParamsScope::FullHistory
                    && let Some(tools) = patch.tools
                {
                    state.replace_tools(tools);
                }
            }
        })
    }
}

impl PluginHostAdapter {
    fn with_hook(&self, hook: HookName) -> impl Iterator<Item = &PreparedPlugin> {
        self.plugins.iter().filter(move |conn| conn.has_hook(hook))
    }
}

async fn enrich<P, O>(conn: &PreparedPlugin, hook: HookName, params: &P) -> Option<O>
where
    P: Serialize + Sync,
    O: DeserializeOwned,
{
    match conn.call_hook(hook, params).await {
        Ok(outcome) => Some(outcome),
        Err(failed) => {
            // Enrichment hooks fail open, but never silently: the pipeline
            // continues with the prior payload and the failure is logged.
            tracing::warn!(
                plugin = %conn.id(),
                hook = hook.as_str(),
                "hook failed; continuing with prior payload: {failed}"
            );
            None
        }
    }
}
