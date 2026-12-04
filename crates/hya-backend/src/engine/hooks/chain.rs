use std::collections::BTreeSet;
use std::sync::Arc;

use hya_native_v3_wire::domain::{Envelope, ModelRef, SessionId};
use hya_tool::host_runtime::{HostError, NativeTurnAdmitInput, NativeTurnAdmitOutcome};
use hya_tool::{Action, Decision, Resource, effects::EffectClass};
use serde_json::Value;

use super::*;

/// Host dispatch for named observations and session-aware custom calls.
#[async_trait::async_trait]
pub(crate) trait ScopedHook: Send + Sync {
    /// Whether at least one event point is admitted by the binding.
    fn observes(&self, admits: &dyn Fn(&str) -> bool) -> bool;

    /// Dispatch an envelope at the binding's admitted point names.
    fn observe(&self, envelope: &Envelope, admits: &dyn Fn(&str) -> bool);

    /// Invoke a custom hook in the caller's session scope.
    async fn invoke_declared(
        &self,
        session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Result<Option<Value>, HostError>;
}

/// One hook source in a [`HookChain`], with its scope.
#[derive(Clone)]
pub struct HookEntry {
    hook: Arc<dyn NativeHook>,
    /// Hook names (`tool.execute.before`, `hya/goal:evaluate`, …) this entry
    /// admits; `None` admits every point the hook implements.
    admits: Option<Arc<BTreeSet<String>>>,
    events: bool,
    live_events: bool,
    _owner: Option<Arc<dyn crate::engine::RuntimeSourceOwner>>,
    chat_params_scope: ChatParamsScope,
    chat_params_hook: Option<Arc<dyn ChatParamsHook>>,
    tool_hooks: Option<Arc<[HostToolHook]>>,
    scoped_hook: Option<Arc<dyn ScopedHook>>,
}

impl HookEntry {
    /// An entry admitting every point `hook` implements.
    #[must_use]
    pub fn new(hook: Arc<dyn NativeHook>) -> Self {
        Self {
            hook,
            admits: None,
            events: true,
            live_events: false,
            _owner: None,
            chat_params_scope: ChatParamsScope::default(),
            chat_params_hook: None,
            tool_hooks: None,
            scoped_hook: None,
        }
    }

    /// Restrict the entry to the hook references an agent declares
    /// (`<bundle>/hook/<name>`).
    #[must_use]
    pub(crate) fn scoped(hook: Arc<dyn NativeHook>, references: &[String]) -> Self {
        Self {
            admits: Some(Arc::new(
                references
                    .iter()
                    .filter_map(|name| {
                        name.rsplit_once("/hook/")
                            .map(|(_, local)| local.to_string())
                    })
                    .collect(),
            )),
            ..Self::new(hook)
        }
    }

    /// Keep `owner` (the source process handle) alive with the entry.
    #[must_use]
    pub fn retaining(
        hook: Arc<dyn NativeHook>,
        owner: Arc<dyn crate::engine::RuntimeSourceOwner>,
    ) -> Self {
        let tool_hooks = owner.tool_hooks();
        Self {
            tool_hooks,
            _owner: Some(owner),
            ..Self::new(hook)
        }
    }

    pub(crate) fn retain_owner(
        mut self,
        owner: Arc<dyn crate::engine::RuntimeSourceOwner>,
    ) -> Self {
        self._owner = Some(owner);
        self
    }

    /// Narrow the entry to the names it already admits that `references`
    /// (`<bundle>/hook/<name>`) also admit.
    #[must_use]
    pub(crate) fn restrict(self, references: &[String]) -> Self {
        let narrowed = Self::scoped(Arc::clone(&self.hook), references)
            .admits
            .map(|names| match &self.admits {
                Some(current) => Arc::new(names.intersection(current).cloned().collect()),
                None => names,
            });
        Self {
            admits: narrowed,
            ..self
        }
    }

    /// Select the history visible to a native chat-params hook.
    #[must_use]
    pub(crate) fn with_chat_params_scope(mut self, scope: ChatParamsScope) -> Self {
        self.chat_params_scope = scope;
        self
    }

    /// Use host-side dispatch for a process hook that negotiates its own scope.
    #[must_use]
    pub(crate) fn with_chat_params_hook(mut self, hook: Arc<dyn ChatParamsHook>) -> Self {
        self.chat_params_hook = Some(hook);
        self
    }

    /// Use explicit host registrations for tool dispatch on this entry.
    #[must_use]
    pub(crate) fn with_tool_hooks(mut self, hooks: Arc<[HostToolHook]>) -> Self {
        self.tool_hooks = Some(hooks);
        self
    }

    /// Use named, scope-aware dispatch for events and custom calls.
    #[must_use]
    pub(crate) fn with_scoped_hook(mut self, hook: Arc<dyn ScopedHook>) -> Self {
        self.scoped_hook = Some(hook);
        self
    }

    /// Include transient stream envelopes for process hooks.
    pub(crate) fn with_live_events(mut self) -> Self {
        self.live_events = true;
        self
    }

    /// The same entry without event delivery (it reaches the source elsewhere).
    #[must_use]
    pub(crate) fn without_events(mut self) -> Self {
        self.events = false;
        self
    }

    /// The hook source.
    #[must_use]
    pub fn hook(&self) -> &Arc<dyn NativeHook> {
        &self.hook
    }

    fn admits(&self, name: &str) -> bool {
        self.admits
            .as_ref()
            .is_none_or(|names| names.contains(name))
    }

    fn handles(&self, point: HookPoint) -> bool {
        self.admits(point.name()) && self.hook.hook_points().contains(&point)
    }

    fn observes(&self, live: bool) -> bool {
        self.events
            && (!live || self.live_events)
            && self.scoped_hook.as_ref().map_or_else(
                || self.handles(HookPoint::EventObserve),
                |hook| hook.observes(&|name| self.admits(name)),
            )
    }

    fn declares(&self, point: &str) -> bool {
        self.admits(point) && self.hook.declared_points().iter().any(|p| p == point)
    }
}

/// Ordered hook entries dispatched for one binding.
///
/// Rewrite hooks feed each output into the next entry. A veto or a
/// compaction skip stops the chain; observers fan out to every entry. A
/// failing entry is logged and skipped. Bundle-declared points are answered by
/// the latest entry that answers.
#[derive(Clone, Default)]
pub struct HookChain {
    entries: Vec<HookEntry>,
    scope_pin: Option<crate::engine::catalog_scope::ScopePin>,
}

enum AfterEntry<'a> {
    Host(&'a HostToolHook),
    Native(&'a Arc<dyn NativeHook>),
}

fn warn(hook: &dyn NativeHook, point: &str, error: &HostError) {
    tracing::warn!(hook_id = hook.id(), point, %error, "hook failed; skipping it");
}

impl HookChain {
    /// A chain in dispatch order.
    #[must_use]
    pub fn new(entries: Vec<HookEntry>) -> Self {
        #[cfg(test)]
        super::publish_counts::CHAIN_BUILDS.with(|n| n.set(n.get() + 1));
        Self {
            entries,
            scope_pin: None,
        }
    }

    pub(crate) fn with_scope_pin(
        mut self,
        pin: Option<crate::engine::catalog_scope::ScopePin>,
    ) -> Self {
        self.scope_pin = pin;
        self
    }

    pub(crate) fn scope_pin(&self) -> Option<crate::engine::catalog_scope::ScopePin> {
        self.scope_pin.clone()
    }

    /// A chain of unscoped entries.
    #[must_use]
    pub fn of_hooks(hooks: impl IntoIterator<Item = Arc<dyn NativeHook>>) -> Self {
        Self::new(hooks.into_iter().map(HookEntry::new).collect())
    }

    /// Concatenate chains in order.
    #[must_use]
    pub(crate) fn concat<'a>(chains: impl IntoIterator<Item = &'a HookChain>) -> Self {
        Self::new(
            chains
                .into_iter()
                .flat_map(|chain| chain.entries.iter().cloned())
                .collect(),
        )
    }

    /// Append an entry.
    pub(crate) fn push(&mut self, entry: HookEntry) {
        self.entries.push(entry);
    }

    /// The entries in dispatch order.
    #[must_use]
    pub(crate) fn entries(&self) -> &[HookEntry] {
        &self.entries
    }

    /// Whether the chain has no entries.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn matching(&self, point: HookPoint) -> impl Iterator<Item = &Arc<dyn NativeHook>> {
        self.entries
            .iter()
            .filter(move |entry| entry.handles(point))
            .map(HookEntry::hook)
    }

    /// Whether any entry implements `point`.
    #[must_use]
    pub fn handles(&self, point: HookPoint) -> bool {
        self.matching(point).next().is_some()
    }

    pub(crate) fn observes(&self, live: bool) -> bool {
        self.entries.iter().any(|entry| entry.observes(live))
    }

    /// Deliver an envelope to every eligible event observer.
    pub(crate) fn dispatch_event(&self, envelope: &Envelope) {
        self.enqueue_scoped_events(envelope);
        self.dispatch_legacy_event(envelope);
    }

    /// Send conduit observers directly to their host queues before entering
    /// the best-effort callback FIFO. Return whether the FIFO has any work.
    pub(crate) fn enqueue_scoped_events(&self, envelope: &Envelope) -> bool {
        let mut legacy = false;
        for entry in &self.entries {
            if entry.observes(envelope.seq.0 == 0) {
                if let Some(hook) = &entry.scoped_hook {
                    hook.observe(envelope, &|name| entry.admits(name));
                } else {
                    legacy = true;
                }
            }
        }
        legacy
    }

    pub(crate) fn dispatch_legacy_event(&self, envelope: &Envelope) {
        for entry in &self.entries {
            if entry.scoped_hook.is_none() && entry.observes(envelope.seq.0 == 0) {
                entry.hook.on_event(envelope);
            }
        }
    }

    /// Whether every entry's source can still serve calls.
    #[must_use]
    pub(crate) fn is_healthy(&self) -> bool {
        self.entries.iter().all(|entry| entry.hook.is_healthy())
    }

    /// Identity of the chain's `permission.ask` decisions; `None` unless every
    /// entry admits and pins `permission.ask`.
    #[must_use]
    pub(crate) fn permission_identity(&self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut bytes = b"hya.hook.permission-chain/v1".to_vec();
        for entry in &self.entries {
            if !entry.admits(HookPoint::PermissionAsk.name()) {
                return None;
            }
            bytes.extend_from_slice(&entry.hook.permission_identity()?);
        }
        Some(Sha256::digest(bytes).into())
    }

    /// `permission.ask`: the first decision wins.
    pub async fn permission_ask(
        &self,
        session: Option<SessionId>,
        action: Action,
        resource: &Resource,
    ) -> Option<Decision> {
        for hook in self.matching(HookPoint::PermissionAsk) {
            match hook.permission_ask(session, action.clone(), resource).await {
                Ok(Some(decision)) => return Some(decision),
                Ok(None) => {}
                Err(error) => warn(hook.as_ref(), "permission.ask", &error),
            }
        }
        None
    }

    /// `permission.approve`: the first decision wins.
    pub(crate) async fn permission_approve(
        &self,
        input: NativePermissionApproveInput,
    ) -> Option<Decision> {
        for hook in self.matching(HookPoint::PermissionApprove) {
            match hook.permission_approve(input.clone()).await {
                Ok(Some(decision)) => return Some(decision),
                Ok(None) => {}
                Err(error) => warn(hook.as_ref(), "permission.approve", &error),
            }
        }
        None
    }

    /// `tool.visibility`: hides accumulate, `allow_only` intersects.
    pub(crate) async fn tool_visibility(
        &self,
        input: ToolVisibilityInput,
    ) -> ToolVisibilityOutcome {
        let mut remaining = input.candidate_tools.clone();
        let mut hidden: Vec<String> = Vec::new();
        let mut allow_only = false;
        for hook in self.matching(HookPoint::ToolVisibility) {
            let step = ToolVisibilityInput {
                candidate_tools: remaining.clone(),
                ..input.clone()
            };
            match hook.tool_visibility(step).await {
                Ok(ToolVisibilityOutcome::Preserve) => {}
                Ok(ToolVisibilityOutcome::Hide { tools }) => {
                    remaining.retain(|name| !tools.contains(name));
                    for tool in tools {
                        if !hidden.contains(&tool) {
                            hidden.push(tool);
                        }
                    }
                }
                Ok(ToolVisibilityOutcome::AllowOnly { tools }) => {
                    remaining.retain(|name| tools.contains(name));
                    allow_only = true;
                }
                Err(error) => warn(hook.as_ref(), "tool.visibility", &error),
            }
        }
        if allow_only {
            ToolVisibilityOutcome::AllowOnly { tools: remaining }
        } else if !hidden.is_empty() {
            ToolVisibilityOutcome::Hide { tools: hidden }
        } else {
            ToolVisibilityOutcome::Preserve
        }
    }

    /// `command.execute.before`: rewrites the command text until a hook
    /// claims the command.
    pub(crate) async fn command_execute_before(
        &self,
        mut input: NativeCommandBeforeInput,
    ) -> NativeCommandBeforeOutcome {
        for hook in self.matching(HookPoint::CommandExecuteBefore) {
            match hook.command_execute_before(input.clone()).await {
                Ok(NativeCommandBeforeOutcome::Continue { text }) => input.text = text,
                Ok(claimed @ NativeCommandBeforeOutcome::ExecuteUserTool { .. }) => {
                    return claimed;
                }
                Err(error) => warn(hook.as_ref(), "command.execute.before", &error),
            }
        }
        NativeCommandBeforeOutcome::Continue { text: input.text }
    }

    /// `experimental.text.complete`: rewrites completed assistant text.
    pub(crate) async fn text_complete(&self, mut input: NativeTextCompleteInput) -> String {
        for hook in self.matching(HookPoint::TextComplete) {
            match hook.text_complete(input.clone()).await {
                Ok(text) => input.text = text,
                Err(error) => warn(hook.as_ref(), "text.complete", &error),
            }
        }
        input.text
    }

    /// `message.user.before`: rewrites user text before admission.
    pub async fn message_user_before(&self, mut input: NativeMessageUserBeforeInput) -> String {
        for hook in self.matching(HookPoint::MessageUserBefore) {
            match hook.message_user_before(input.clone()).await {
                Ok(text) => input.text = text,
                Err(error) => warn(hook.as_ref(), "message.user.before", &error),
            }
        }
        input.text
    }

    /// `turn.admit`: wait for readiness in order, then admit with accumulated steering.
    pub(crate) async fn turn_admit(
        &self,
        input: NativeTurnAdmitInput,
    ) -> Result<Vec<String>, HostError> {
        let mut steering = Vec::new();
        for hook in self.matching(HookPoint::TurnAdmit) {
            match hook.turn_admit(input.clone()).await? {
                NativeTurnAdmitOutcome::Admit => {}
                NativeTurnAdmitOutcome::Defer { until } => {
                    until.await.map_err(|_| {
                        HostError::Unavailable(format!(
                            "admission hook `{}` dropped readiness",
                            hook.id()
                        ))
                    })?;
                }
                NativeTurnAdmitOutcome::Refuse { reason } => {
                    return Err(HostError::InvalidInput(reason));
                }
                NativeTurnAdmitOutcome::Steer { message } => steering.push(message),
            }
        }
        Ok(steering)
    }

    /// Apply each chat-params hook to the upcoming completion in dispatch order.
    pub(crate) async fn chat_params(
        &self,
        context: ChatParamsContext,
        request: &mut hya_provider::CompletionRequest,
    ) {
        self.chat_params_with_edits(context, request).await;
    }

    pub(crate) async fn chat_params_with_edits(
        &self,
        context: ChatParamsContext,
        request: &mut hya_provider::CompletionRequest,
    ) -> super::chat_params::ChatParamsEdits {
        let mut state = ChatParamsState::new(request);
        for entry in self
            .entries
            .iter()
            .filter(|entry| entry.handles(HookPoint::ChatParams))
        {
            if let Some(hook) = entry.chat_params_hook.as_deref().or_else(|| {
                entry
                    ._owner
                    .as_deref()
                    .and_then(|owner| owner.chat_params_hook())
            }) {
                hook.patch_chat_params(&context, &mut state).await;
                continue;
            }
            let scope = entry.chat_params_scope;
            let scalars = state.scalar_params();
            let mut params = scalars.clone();
            state.add_history(scope, &mut params);
            let input = NativeChatParamsInput {
                session: context.session,
                root_session: context.root_session,
                agent: context.agent.clone(),
                message: context.message,
                params: Value::Object(params),
            };
            let result = entry
                .hook
                .chat_params(input)
                .await
                .and_then(|outcome| state.apply_native_patch(scope, &scalars, outcome));
            if let Err(error) = result {
                warn(entry.hook.as_ref(), "chat.params", &error);
            }
        }
        state.finish()
    }

    /// `tool.execute.before`: rewrites arguments; the first veto wins.
    pub async fn tool_execute_before(
        &self,
        input: NativeToolBeforeInput,
    ) -> NativeToolBeforeOutcome {
        self.dispatch_tool_before(
            input,
            None,
            &TurnHookGrants::default(),
            std::path::Path::new("."),
        )
        .await
    }

    pub(crate) async fn dispatch_tool_before(
        &self,
        input: NativeToolBeforeInput,
        effect: Option<EffectClass>,
        cache: &TurnHookGrants,
        workdir: &std::path::Path,
    ) -> NativeToolBeforeOutcome {
        let mut shared = Arc::new(input);
        for entry in &self.entries {
            if !entry.handles(HookPoint::ToolExecuteBefore) {
                continue;
            }
            if let Some(hooks) = &entry.tool_hooks {
                for hook in hooks
                    .iter()
                    .filter(|hook| hook.handles(HookPoint::ToolExecuteBefore))
                {
                    if !hook.matches(&shared.tool, effect, None) {
                        continue;
                    }
                    match hook.before(&shared, cache, effect, workdir).await {
                        BeforeHookOutcome::Rewrite(input) => {
                            Arc::make_mut(&mut shared).input = input
                        }
                        BeforeHookOutcome::Veto(reason) => {
                            return NativeToolBeforeOutcome::Veto { reason };
                        }
                        BeforeHookOutcome::Continue | BeforeHookOutcome::Grant { .. } => {}
                    }
                }
            } else {
                match entry.hook.tool_execute_before((*shared).clone()).await {
                    Ok(NativeToolBeforeOutcome::Continue { input }) => {
                        Arc::make_mut(&mut shared).input = input
                    }
                    Ok(veto @ NativeToolBeforeOutcome::Veto { .. }) => return veto,
                    Err(error) => warn(entry.hook.as_ref(), "tool.execute.before", &error),
                }
            }
        }
        NativeToolBeforeOutcome::Continue {
            input: Arc::unwrap_or_clone(shared).input,
        }
    }

    pub(crate) fn needs_before_effects(&self, name: &str, parallel: bool) -> bool {
        self.entries.iter().any(|entry| {
            entry.handles(HookPoint::ToolExecuteBefore)
                && entry.tool_hooks.as_ref().map_or(parallel, |hooks| {
                    hooks
                        .iter()
                        .any(|hook| hook.needs_before_effects(name, parallel))
                })
        })
    }

    pub(crate) fn has_tool_after(&self, name: &str, effect: Option<EffectClass>) -> bool {
        self.after_entries(name, effect, None).any(|_| true)
    }

    pub(crate) fn needs_ordered_tool_after(&self, name: &str, effect: Option<EffectClass>) -> bool {
        self.after_entries(name, effect, None)
            .any(|entry| match entry {
                AfterEntry::Host(hook) => hook.requires_ordered_completion(),
                AfterEntry::Native(_) => true,
            })
    }

    fn after_entries<'a>(
        &'a self,
        name: &'a str,
        effect: Option<EffectClass>,
        notices: Option<bool>,
    ) -> impl Iterator<Item = AfterEntry<'a>> {
        self.entries
            .iter()
            .filter(|entry| entry.handles(HookPoint::ToolExecuteAfter))
            .flat_map(move |entry| {
                let explicit = entry
                    .tool_hooks
                    .as_deref()
                    .into_iter()
                    .flatten()
                    .filter(move |hook| {
                        hook.handles(HookPoint::ToolExecuteAfter)
                            && hook.matches(name, effect, notices)
                    })
                    .map(AfterEntry::Host);
                let legacy = entry
                    .tool_hooks
                    .is_none()
                    .then_some(AfterEntry::Native(&entry.hook));
                legacy.into_iter().chain(explicit)
            })
    }

    /// `tool.execute.after`: rewrites the tool result.
    pub(crate) async fn tool_execute_after(&self, input: NativeToolAfterInput) -> NativeToolResult {
        match self.dispatch_tool_after(input.clone(), None).await {
            Some(result) => result,
            None => input.result,
        }
    }

    pub(crate) async fn dispatch_tool_after(
        &self,
        input: NativeToolAfterInput,
        effect: Option<EffectClass>,
    ) -> Option<NativeToolResult> {
        let shared = Arc::new(input);
        let mut current = Arc::clone(&shared);
        for entry in self.after_entries(&shared.tool, effect, Some(shared.notices)) {
            let result = match entry {
                AfterEntry::Host(hook) => hook.after(&current).await,
                AfterEntry::Native(hook) => match hook.tool_execute_after((*current).clone()).await
                {
                    Ok(NativeToolAfterOutcome::Continue { result }) => Some(result),
                    Err(error) => {
                        warn(hook.as_ref(), "tool.execute.after", &error);
                        None
                    }
                },
            };
            if let Some(result) = result
                && result != current.result
            {
                Arc::make_mut(&mut current).result = result;
            }
        }
        (current.result != shared.result).then(|| Arc::unwrap_or_clone(current).result)
    }

    /// `model.fallback`: the first named model wins.
    pub(crate) async fn model_fallback(&self, input: NativeModelFallbackInput) -> Option<ModelRef> {
        for hook in self.matching(HookPoint::ModelFallback) {
            match hook.model_fallback(input.clone()).await {
                Ok(Some(model)) => return Some(model),
                Ok(None) => {}
                Err(error) => warn(hook.as_ref(), "model.fallback", &error),
            }
        }
        None
    }

    /// `compaction.before`: a skip stops the chain; the last replacement wins.
    pub(crate) async fn compaction_before(
        &self,
        input: NativeCompactionBeforeInput,
    ) -> NativeCompactionDecision {
        let mut replacement = None;
        for hook in self.matching(HookPoint::CompactionBefore) {
            match hook.compaction_before(input.clone()).await {
                Ok(NativeCompactionDecision::Proceed) => {}
                Ok(NativeCompactionDecision::Replace { instructions }) => {
                    replacement = Some(instructions);
                }
                Ok(skip @ NativeCompactionDecision::Skip { .. }) => return skip,
                Err(error) => warn(hook.as_ref(), "compaction.before", &error),
            }
        }
        replacement.map_or(NativeCompactionDecision::Proceed, |instructions| {
            NativeCompactionDecision::Replace { instructions }
        })
    }

    /// `compaction.after` observers.
    pub(crate) async fn compaction_after(&self, input: NativeCompactionAfterInput) {
        for hook in self.matching(HookPoint::CompactionAfter) {
            if let Err(error) = hook.compaction_after(input.clone()).await {
                warn(hook.as_ref(), "compaction.after", &error);
            }
        }
    }

    /// `session.start` observers.
    pub(crate) async fn session_start(&self, session: SessionId) {
        for hook in self.matching(HookPoint::SessionStart) {
            if let Err(error) = hook
                .session_start(NativeSessionLifecycleInput { session })
                .await
            {
                warn(hook.as_ref(), "session.start", &error);
            }
        }
    }

    /// `session.end` observers.
    pub(crate) async fn session_end(&self, session: SessionId) {
        for hook in self.matching(HookPoint::SessionEnd) {
            if let Err(error) = hook
                .session_end(NativeSessionLifecycleInput { session })
                .await
            {
                warn(hook.as_ref(), "session.end", &error);
            }
        }
    }

    /// `model.stream.permit`: every entry's guard, held together.
    pub(crate) async fn model_stream_permit(
        &self,
        input: NativeStreamPermitInput,
    ) -> Result<Vec<NativeStreamPermit>, HostError> {
        let mut permits = Vec::new();
        for hook in self.matching(HookPoint::ModelStreamPermit) {
            if let Some(permit) = hook.model_stream_permit(input.clone()).await? {
                permits.push(permit);
            }
        }
        Ok(permits)
    }

    /// `turn.stop` observers, awaited in order; `true` when one held back
    /// work of its own.
    pub(crate) async fn turn_stop(&self, input: NativeTurnStopInput) -> bool {
        let mut held = false;
        for hook in self.matching(HookPoint::TurnStop) {
            match hook.turn_stop(input.clone()).await {
                Ok(stopped) => held |= stopped,
                Err(error) => warn(hook.as_ref(), "turn.stop", &error),
            }
        }
        held
    }

    /// `session.close.before`: latest entry first; the first error refuses.
    ///
    /// # Errors
    /// The refusing hook's error.
    pub(crate) async fn session_close(
        &self,
        input: NativeSessionCloseInput,
    ) -> Result<(), HostError> {
        let hooks: Vec<_> = self.matching(HookPoint::SessionClose).collect();
        for hook in hooks.into_iter().rev() {
            hook.session_close(input.clone()).await?;
        }
        Ok(())
    }

    /// `run.headless`: every entry's pending-work line, in order.
    pub(crate) async fn headless_run(&self, input: NativeHeadlessRunInput) -> Vec<String> {
        let mut lines = Vec::new();
        for hook in self.matching(HookPoint::HeadlessRun) {
            match hook.headless_run(input.clone()).await {
                Ok(Some(line)) => lines.push(line),
                Ok(None) => {}
                Err(error) => warn(hook.as_ref(), "run.headless", &error),
            }
        }
        lines
    }

    /// `session.restore`: every entry's restore text, in order.
    pub(crate) async fn session_restore(&self, session: SessionId) -> Vec<String> {
        let mut texts = Vec::new();
        for hook in self.matching(HookPoint::SessionRestore) {
            match hook
                .session_restore(NativeSessionRestoreInput { session })
                .await
            {
                Ok(Some(text)) => texts.push(text),
                Ok(None) => {}
                Err(error) => warn(hook.as_ref(), "session.restore", &error),
            }
        }
        texts
    }

    /// `runtime.restored` observers, every one; the first failure (a
    /// bundle that could not install its recovered work) is returned.
    ///
    /// # Errors
    /// The first observer's error.
    pub(crate) async fn runtime_restored(&self) -> Result<(), HostError> {
        let mut first = None;
        for hook in self.matching(HookPoint::RuntimeRestored) {
            if let Err(error) = hook.runtime_restored().await {
                warn(hook.as_ref(), "runtime.restored", &error);
                first.get_or_insert(error);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Whether any entry implements the bundle-declared point `point`.
    #[must_use]
    pub(crate) fn declares(&self, point: &str) -> bool {
        self.entries.iter().any(|entry| entry.declares(point))
    }

    /// Dispatch the bundle-declared point `point`: the latest entry that
    /// answers wins; `None` when no entry answered.
    pub(crate) async fn invoke_declared(&self, point: &str, input: Value) -> Option<Value> {
        self.invoke_declared_in(None, point, input).await
    }

    /// Dispatch a custom point with the caller's optional session.
    pub(crate) async fn invoke_declared_in(
        &self,
        session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Option<Value> {
        for entry in self
            .entries
            .iter()
            .rev()
            .filter(|entry| entry.declares(point))
        {
            let result = if let Some(hook) = &entry.scoped_hook {
                hook.invoke_declared(session, point, input.clone()).await
            } else {
                entry.hook.invoke_declared(point, input.clone()).await
            };
            match result {
                Ok(Some(reply)) => return Some(reply),
                Ok(None) => {}
                Err(error) => warn(entry.hook.as_ref(), point, &error),
            }
        }
        None
    }
}
