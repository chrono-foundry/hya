//! The shared catalog stops at the ordinary offered list. Only this turn
//! owns the selected view. A chat.params edit never becomes its next input.
use super::{invocation::TurnContext, messages};
use crate::core_kernel::{CoreError, kernel::tools};
use crate::engine::{
    engine::CodeTool, hooks::ToolVisibilityOutcome, runtime_registry::CompiledResourceView,
};
use crate::modules::{
    ModuleError, ToolCandidate, ToolCodeMode, ToolRef, ToolSelection, ToolSelectionInput,
};
use hya_domain::domain::{AgentName, ConfigGeneration, ModelRef, ToolName, ToolSchema};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU32, Ordering},
};

pub(super) struct SelectedTools {
    pub required: Vec<ToolName>,
    pub tokens: usize,
    costs: Vec<usize>,
    generation: ConfigGeneration,
    resources: Weak<CompiledResourceView>,
    visibility: ToolVisibilityOutcome,
    agent: AgentName,
    provider: String,
    model: String,
    code: Option<CodeTool>,
    window: Option<u64>,
    interactive: bool,
    recovered: Option<u32>,
}

impl SelectedTools {
    pub(super) fn final_tokens(
        &self,
        before: Option<&[ToolSchema]>,
        tools: &[ToolSchema],
    ) -> Result<usize, CoreError> {
        let Some(before) = before else {
            return Ok(self.tokens);
        };
        if !crate::engine::hooks::chat_params::valid_tool_reduction(before, tools, &self.required) {
            return Err(CoreError::Invalid(
                "invalid chat.params tool selection".into(),
            ));
        }
        // Reuse the estimates from selection. Serializing the remaining
        // schemas again would penalize a hook that removed a single item.
        let mut kept = tools.iter().peekable();
        let mut sum = 0;
        for (t, cost) in before.iter().zip(&self.costs) {
            if kept.next_if(|next| next.name == t.name).is_some() {
                sum += cost;
            }
        }
        Ok(sum)
    }
}

// Consecutive, nonzero, scoped references let us check a reply without a
// name map. Reserve a whole interval atomically even across concurrent turns.
fn references(count: usize) -> Result<u32, CoreError> {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let n = u32::try_from(count)
        .map_err(|_| CoreError::Invalid("too many tool declarations".into()))?;
    loop {
        let prev = LAST.fetch_add(n, Ordering::Relaxed);
        if prev.checked_add(n).is_some() {
            return Ok(prev.wrapping_add(1));
        }
        // This interval crossed zero. Discard it and reserve a fresh one.
    }
}

impl TurnContext {
    pub(super) fn check_offered(
        &self,
        model: &ModelRef,
        offered: &[ToolSchema],
    ) -> Result<(), crate::provider::ProviderError> {
        if self.modules.tools.is_none() {
            return Ok(());
        }
        let name = messages::bare_model_name(model);
        for t in offered {
            let n = t.name.as_str();
            if !tools::is_reserved(n)
                && !self
                    .resources
                    .tool(n)
                    .is_some_and(|r| r.contract.serves_model(&name))
            {
                return Err(crate::provider::ProviderError::Incompatible(format!(
                    "tool {n} unavailable on {model}"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn check_tools(&self) -> Result<(), CoreError> {
        if self
            .modules
            .tools
            .as_ref()
            .and_then(|s| s.binding())
            .is_some_and(|b| b.revoked.is_cancelled())
        {
            return Err(CoreError::Invalid("tool selector grant revoked".into()));
        }
        Ok(())
    }

    /// None means the harness still owns the selected list.
    pub(super) async fn tools_for_prompt(
        &self,
        model: &ModelRef,
        cache: &mut Option<Box<SelectedTools>>,
        round: u32,
    ) -> Result<Option<Vec<ToolSchema>>, CoreError> {
        let res = &self.resources;
        let vis = self
            .engine
            .tool_visibility_outcome(self.session, Some(&self.agent.name), res, self.depth)
            .await;
        let gen_ = self.engine.generation_for_session(Some(self.session));
        let code = gen_.code_tool.as_ref();
        let actions = self.engine.action_mode.is_some();
        let baseline = || {
            if actions {
                // This per-run subset must never enter the normal shared cache.
                let schemas = messages::filtered_tool_schemas(res, &vis, code, model);
                let narrow = |s: ToolSchema| res.tool(s.name.as_str())?.action_schema(s);
                return schemas.into_iter().filter_map(narrow).collect();
            }
            let build = || {
                let mut tools = messages::filtered_tool_schemas(res, &vis, code, model);
                tools.extend_from_slice(self.binding.kernel_tools());
                tools
            };
            if matches!(vis, ToolVisibilityOutcome::Preserve) {
                self.engine.turn_caches.offered(res, model, code, build)
            } else {
                build()
            }
        };
        let Some(selector) = self.modules.tools.as_ref() else {
            return Ok(Some(baseline()));
        };
        self.check_tools()?;
        let interactive = self.engine.interaction.is_available();
        let route = gen_.provider_router().route(model);
        let base = model
            .as_str()
            .split_once('#')
            .map_or(model.as_str(), |(m, _)| m);
        let (provider, id) = base
            .split_once('/')
            .unwrap_or_else(|| (route.as_ref().map_or("", |r| r.provider_id()), base));
        let window = route
            .as_ref()
            .map(|r| u64::from(r.capabilities().max_context))
            .filter(|&w| w != 0);
        // Depth and Actions mode are fixed for the turn. Declarations and
        // their contracts are immutable for this resource view and generation.
        if let Some(old) = cache.as_deref()
            && old.resources.as_ptr() == Arc::as_ptr(res)
            && old.generation == self.binding.generation()
            && old.agent == self.agent.name
            && old.code.as_ref() == code
            && old.interactive == interactive
            && old.window == window
            && old.model == id
            && old.provider == provider
            && old.recovered.is_none_or(|r| r == round)
            && (old.visibility == vis || same_visibility(res, &old.visibility, &vis, model))
        {
            return Ok(None);
        }
        let mut tools = baseline();
        let entry = code.filter(|c| tools::is_offered(&tools, &c.name));
        let code_mode = match entry {
            None => ToolCodeMode::Disabled,
            Some(c) if c.exclusive => ToolCodeMode::Exclusive,
            Some(_) => ToolCodeMode::Shared,
        };
        let protected = entry.filter(|c| c.exclusive || res.has_code_only_tools());
        let mut required = Vec::new();
        let mut costs = Vec::with_capacity(tools.len());
        let mut candidates = Vec::with_capacity(tools.len());
        let mut indices = Vec::with_capacity(tools.len());
        let first = references(tools.len())?;
        for (idx, t) in tools.iter().enumerate() {
            let n = t.name.as_str();
            let cost = self.engine.token_accounting.estimate_tool(t);
            costs.push(cost);
            if tools::is_reserved(n)
                || res.is_undeniable(n)
                || res.tool(n).is_some_and(|r| r.tool.ends_turn())
                || protected.is_some_and(|c| &*c.name == n)
            {
                required.push(t.name.clone());
            } else {
                candidates.push(ToolCandidate {
                    tool_ref: ToolRef(first + indices.len() as u32),
                    name: n,
                    description: &t.description,
                    estimated_tokens: cost as u64,
                });
                indices.push(idx);
            }
        }
        let decision = if candidates.is_empty() {
            Some(ToolSelection::Preserve)
        } else {
            let input = ToolSelectionInput {
                provider,
                model: id,
                agent: self.agent.name.as_str(),
                depth: self.depth,
                interactive,
                actions,
                code_mode,
                window_tokens: window,
                candidates: &candidates,
            };
            self.decide(
                "tools",
                selector.binding(),
                async { selector.select(&input).await.map(Some) },
                || None,
            )
            .await?
        };
        let recovered = decision.is_none().then_some(round);
        if let Some(ToolSelection::Select(selected)) = decision {
            let invalid =
                || CoreError::Invalid(format!("tools policy: {}", ModuleError::InvalidDecision));
            let mut keep = vec![true; tools.len()];
            for &i in &indices {
                keep[i] = false;
            }
            for ToolRef(id) in selected {
                let offset = id.checked_sub(first).ok_or_else(invalid)?;
                let &i = indices.get(offset as usize).ok_or_else(invalid)?;
                if std::mem::replace(&mut keep[i], true) {
                    return Err(invalid());
                }
            }
            let mut idx = 0;
            costs.retain(|_| {
                let yes = keep[idx];
                idx += 1;
                yes
            });
            let mut idx = 0;
            tools.retain(|_| {
                let yes = keep[idx];
                idx += 1;
                yes
            });
        }
        *cache = Some(Box::new(SelectedTools {
            required,
            tokens: costs.iter().sum(),
            costs,
            resources: Arc::downgrade(res),
            generation: self.binding.generation(),
            visibility: vis,
            agent: self.agent.name.clone(),
            provider: provider.into(),
            model: id.into(),
            code: code.cloned(),
            window,
            interactive,
            recovered,
        }));
        Ok(Some(tools))
    }
}

fn same_visibility(
    res: &CompiledResourceView,
    before: &ToolVisibilityOutcome,
    after: &ToolVisibilityOutcome,
    model: &ModelRef,
) -> bool {
    let model = messages::bare_model_name(model);
    res.tool_declarations().iter().all(|s| {
        let n = s.name.as_str();
        !res.advertises(n)
            || res.tool(n).is_none_or(|r| {
                let visible = |v| messages::tool_visible_by_outcome(n, r.tool.name(), v);
                visible(before) == visible(after) || !r.contract.serves_model(&model)
            })
    })
}
