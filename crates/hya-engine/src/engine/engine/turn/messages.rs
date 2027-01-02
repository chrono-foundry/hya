//! Build visible tools, messages and prompt data from the recorded turn.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use hya_domain::domain::{ModelRef, Projection, Role, ToolSchema};

use super::invocation::TurnContext;
use crate::core_kernel::kernel::prompt;
pub(super) use crate::core_kernel::kernel::request::AttachmentData;
use crate::core_kernel::kernel::request::compacted_messages;
pub(crate) use crate::core_kernel::kernel::request::map_parts;
use crate::engine::engine::CodeTool;
use crate::engine::hooks::{ToolVisibilityInput, ToolVisibilityOutcome};
use crate::engine::runtime_registry::CompiledResourceView;
use crate::provider::ReasoningEffort;
use crate::tool::{NAMESPACE_SEPARATOR, TargetAction, TargetSource, ToolPermission};
use hya_domain::domain::{AgentName, ConfigGeneration, Event, MessageId, SessionId};

/// The history hook owns the edited suffix, including deletion of the
/// original input. Each tool part encodes a call and its paired outcome.
pub(super) fn validate_hook_history(
    messages: &[hya_domain::domain::Message],
    start: usize,
) -> Result<(), crate::core_kernel::CoreError> {
    use hya_domain::domain::{Message, Part, ToolPartState};
    let invalid = || crate::core_kernel::CoreError::Invalid("invalid chat.params history".into());
    if messages.is_empty() {
        return Err(invalid());
    }
    for message in &messages[start..] {
        match message {
            Message::System { .. } => {}
            Message::User { parts, .. } => {
                if parts.is_empty()
                    || parts
                        .iter()
                        .any(|p| !matches!(p, Part::Text { .. } | Part::Media { .. }))
                {
                    return Err(invalid());
                }
            }
            Message::Assistant {
                parts,
                last_step_start,
                ..
            } => {
                if last_step_start.is_some_and(|i| i > parts.len()) {
                    return Err(invalid());
                }
                let mut calls = std::collections::HashSet::new();
                for part in parts {
                    if let Part::Tool {
                        call_id,
                        name,
                        state,
                        ..
                    } = part
                        && (name.as_str().is_empty()
                            || !calls.insert(call_id)
                            || !matches!(
                                state,
                                ToolPartState::Completed { .. } | ToolPartState::Error { .. }
                            ))
                    {
                        return Err(invalid());
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn delivery_tool<'a>(
    res: &CompiledResourceView,
    offered: &'a [ToolSchema],
) -> Option<&'a str> {
    offered
        .iter()
        .map(|s| s.name.as_str())
        .find(|n| res.tool(n).is_some_and(|t| t.tool.ends_turn()))
}

impl crate::engine::SessionEngine {
    pub(in crate::engine::engine) async fn tool_visibility_outcome(
        &self,
        session: SessionId,
        agent: Option<&AgentName>,
        res: &CompiledResourceView,
        depth: u32,
    ) -> ToolVisibilityOutcome {
        let Some(hooks) = self.active_hook_dispatcher(session) else {
            return ToolVisibilityOutcome::Preserve;
        };
        let mut seen = std::collections::HashSet::new();
        let tools = res
            .tool_declarations()
            .iter()
            .filter_map(|s| {
                let name = s.name.as_str();
                let canonical = res.tool(name).map_or(name, |r| r.tool.name());
                seen.insert(canonical).then(|| canonical.to_owned())
            })
            .collect();
        hooks
            .tool_visibility(ToolVisibilityInput {
                session,
                agent: agent.cloned(),
                candidate_tools: tools,
                interactive: self.interaction.is_available(),
                depth,
            })
            .await
    }
}
use crate::core_kernel::CoreError;
use hya_domain::domain::{
    Message, MessageProjection, PartProjection,
    context::{COMPACT_CONTEXT_MARKER, TOOL_RECOVERY_NOTICE_PREFIX},
};
fn window_messages(proj: &Projection) -> &[MessageProjection] {
    let prefix = format!("{COMPACT_CONTEXT_MARKER}\nPRIOR HANDOFF (generation ");
    let start = proj
        .session
        .messages
        .iter()
        .rposition(|m| m.role == Role::System && collect_text(&m.parts).starts_with(&prefix))
        .map_or(0, |i| i + 1);
    &proj.session.messages[start..]
}

pub(super) fn summary_messages(proj: &Projection) -> Result<Vec<Message>, CoreError> {
    if proj.session.id.is_none() {
        return Err(CoreError::Invalid("session not found".into()));
    }
    let agent = proj
        .session
        .agent
        .clone()
        .unwrap_or_else(|| AgentName::new(crate::engine::MAIN_AGENT_ID));
    let model = proj
        .session
        .model
        .clone()
        .unwrap_or_else(|| ModelRef::new("unknown"));
    Ok(window_messages(proj)
        .iter()
        .filter(|m| {
            m.role != Role::System
                || !collect_text(&m.parts).starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
        })
        .map(|m| match m.role {
            Role::User => Message::User {
                id: m.id,
                parts: map_parts(&m.parts),
            },
            Role::Assistant => Message::Assistant {
                id: m.id,
                agent: agent.clone(),
                model: model.clone(),
                parts: map_parts(&m.parts),
                finish: m.finish,
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
            Role::System => Message::System {
                id: m.id,
                content: collect_text(&m.parts),
            },
        })
        .collect())
}

fn collect_text(parts: &[PartProjection]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Added to the REPL description when the turn can run child agents.
const SCRIPT_AGENTS: &str = "\n\nScripts can also run child agents: `await agent({agent, prompt, description?, result?, model?, effort?, timeout_secs?})` (or `agents.run(...)`) waits for one agent's report and resolves to `{handle, session, status, report, result}`. `result` maps field names to descriptions; the child ends its report with those fields as JSON, which comes back parsed (or `null`). A child gets 600 seconds unless you pass `timeout_secs` (at most 1800).";

pub(super) fn attachment_blobs(proj: &Projection) -> impl Iterator<Item = (String, String)> + '_ {
    compacted_messages(proj)
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| crate::engine::attachments::recorded_attachments(&m.files))
        .map(|a| (a.blob, a.mime))
}

/// The rule against using the shell where a file tool does.
fn shell_rule(res: &CompiledResourceView, tools: &[ToolSchema]) -> Option<String> {
    let offered = tools.iter().filter_map(|s| {
        let name = s.name.as_str();
        Some((name, res.tool(name)?))
    });
    // The names that hya knows come before those that only a bundle has.
    let (known, others): (Vec<_>, Vec<_>) =
        offered.partition(|(name, _)| hya_bus_host::builtin_contracts::contract(name).is_some());
    let offered = [known, others].concat();
    let mut runs = offered.iter();
    let (shell, _) = runs.find(|(_, t)| t.permission == ToolPermission::Command)?;
    use TargetAction::{Edit, Grep, Read, Write};
    let files = [Read, Grep, Edit, Write].into_iter().filter_map(|action| {
        let mut tools = offered.iter();
        let (name, _) = tools.find(|(_, t)| {
            // A tool for patches is no plain replacement of the shell.
            let target = t.contract.target.as_ref();
            target.is_some_and(|t| t.action == Some(action) && t.source != TargetSource::Patch)
        })?;
        Some(*name)
    });
    Some(prompt::shell_rule(shell, &files.collect::<Vec<_>>()))
}

pub(super) fn system_prompt(
    tc: &TurnContext,
    wd: &Path,
    instructions: Option<&str>,
    init: Option<&str>,
    tools: &[ToolSchema],
) -> String {
    let dynamic = tc.modules.tools.is_some();
    let kernel = if tc.engine.action_mode.is_some() {
        prompt::actions(wd, !dynamic)
    } else if dynamic {
        prompt::compose(wd, |_| false, &[], &[], None)
    } else {
        let (lines, rule) = guidance(tc, tools);
        prompt::compose(
            wd,
            |n| crate::core_kernel::kernel::tools::is_offered(tools, n),
            tc.binding.host_tools().lead_lines(),
            &lines,
            rule.as_deref(),
        )
    };
    [
        Some(kernel.as_str()),
        Some(tc.agent.system_prompt.trim_end()),
        instructions,
        init,
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

type ToolLines<'a> = Vec<(&'a str, &'a str)>;

fn guidance<'a>(tc: &'a TurnContext, tools: &'a [ToolSchema]) -> (ToolLines<'a>, Option<String>) {
    let (reg, host) = (tc.binding.tools(), tc.binding.host_tools());
    let lines = tools
        .iter()
        .filter_map(|s| {
            let n = s.name.as_str();
            let line = reg.prompt_line(n).or_else(|| host.prompt_line(n))?;
            Some((n, line))
        })
        .collect();
    let rule = reg
        .file_operations_rule(|n| crate::core_kernel::kernel::tools::is_offered(tools, n))
        .map(str::to_owned)
        .or_else(|| shell_rule(&tc.resources, tools));
    (lines, rule)
}

fn artifact_writer<'a>(tc: &TurnContext, tools: &'a [ToolSchema]) -> Option<&'a str> {
    tools.iter().map(|s| s.name.as_str()).find(|n| {
        tc.resources
            .tool(n)
            .is_some_and(|r| r.contract.action() == Some(TargetAction::Write))
    })
}

/// Budget only. The writable prompt omits the actual tool-dependent text.
pub(super) fn guidance_estimate(tc: &TurnContext, tools: &[ToolSchema]) -> usize {
    let tokenizer = tc.engine.token_accounting.tokenizer();
    if tc.engine.action_mode.is_some() {
        return artifact_writer(tc, tools).map_or(0, |n| {
            tokenizer.count_text(n) + tokenizer.count_text(prompt::WRITE_GUIDANCE)
        });
    }
    let (reg, host) = (tc.binding.tools(), tc.binding.host_tools());
    let lines: usize = tools
        .iter()
        .filter_map(|s| {
            let n = s.name.as_str();
            let line = host
                .lead_lines()
                .iter()
                .find(|(name, _)| name == n)
                .map(|(_, line)| line.as_str())
                .or_else(|| {
                    prompt::KERNEL_TOOLS
                        .iter()
                        .find(|(name, _)| *name == n)
                        .map(|(_, line)| *line)
                })
                .or_else(|| reg.prompt_line(n))
                .or_else(|| host.prompt_line(n))?;
            Some(4 + tokenizer.count_text(n) + tokenizer.count_text(line))
        })
        .sum();
    // Allow for section markers and the file-operation rule.
    if tools.is_empty() { 0 } else { lines + 40 }
}

pub(super) fn append_guidance(tc: &TurnContext, tools: &[ToolSchema], system: &mut Option<String>) {
    let offered = |n: &str| crate::core_kernel::kernel::tools::is_offered(tools, n);
    let mut append = |text: &str| {
        if !text.is_empty() {
            let system = system.get_or_insert_with(String::new);
            if !system.is_empty() {
                system.push_str("\n\n");
            }
            system.push_str(text);
        }
    };
    if tc.engine.action_mode.is_some() {
        if let Some(name) = artifact_writer(tc, tools) {
            append(&format!("Use {name} {}", prompt::WRITE_GUIDANCE));
        }
    } else {
        let (lines, rule) = guidance(tc, tools);
        let section = prompt::tool_lines(offered, tc.binding.host_tools().lead_lines(), &lines);
        append(section.trim_end());
        if let Some(rule) = rule {
            append(&rule);
        }
    }
}

pub(super) fn prompt_digests(
    system: &str,
    tools: &[ToolSchema],
) -> Result<(String, String), crate::core_kernel::CoreError> {
    use sha2::{Digest, Sha256};
    let t = serde_json::to_vec(tools)
        .map_err(|e| crate::core_kernel::CoreError::Invalid(format!("tool schemas: {e}")))?;
    Ok((
        format!("{:x}", Sha256::digest(system.as_bytes())),
        format!("{:x}", Sha256::digest(t)),
    ))
}

pub(super) fn reasoning_for_model(
    m: &ModelRef,
    fb: Option<ReasoningEffort>,
) -> Option<ReasoningEffort> {
    match m.as_str().rsplit_once('#') {
        Some((_, v)) => ReasoningEffort::parse(v),
        None => fb,
    }
}

pub(in crate::engine::engine) fn tool_visible_by_outcome(
    schema: &str,
    canon: &str,
    out: &ToolVisibilityOutcome,
) -> bool {
    match out {
        ToolVisibilityOutcome::Preserve => true,
        ToolVisibilityOutcome::Hide { tools } => !tools.iter().any(|t| t == schema || t == canon),
        ToolVisibilityOutcome::AllowOnly { tools } => {
            tools.iter().any(|t| t == schema || t == canon)
        }
    }
}

pub(super) fn filtered_tool_schemas(
    res: &CompiledResourceView,
    vis: &ToolVisibilityOutcome,
    code: Option<&CodeTool>,
    model: &ModelRef,
) -> Vec<ToolSchema> {
    let model = bare_model_name(model);
    let offered: Vec<_> = res
        .tool_declarations()
        .iter()
        .filter(|s| {
            let n = s.name.as_str();
            res.tool(n).is_some_and(|r| {
                r.contract.serves_model(&model) && tool_visible_by_outcome(n, r.tool.name(), vis)
            }) && res.advertises(n)
        })
        .cloned()
        .collect();
    let Some(code) = code.filter(|c| offered.iter().any(|s| s.name.as_str() == &*c.name)) else {
        return offered;
    };
    let (mut shown, mut names, mut namespaces) = (Vec::new(), Vec::new(), BTreeMap::new());
    for s in offered {
        let n = s.name.as_str();
        match res.tool(n) {
            Some(r) if n != &*code.name && !r.tool.ends_turn() => {
                if r.is_code_only() {
                    let ns = n.rsplit_once(NAMESPACE_SEPARATOR).map_or(n, |(ns, _)| ns);
                    let desc = r.namespace().and_then(|ns| ns.description.clone());
                    namespaces.insert(ns.to_owned(), desc);
                } else if code.exclusive {
                    names.push(s.name);
                } else {
                    shown.push(s);
                }
            }
            _ => shown.push(s),
        }
    }
    if let Some(tool) = shown.iter_mut().find(|s| s.name.as_str() == &*code.name) {
        let text = &mut tool.description;
        if res.has_tool_permission(ToolPermission::Task) {
            text.push_str(SCRIPT_AGENTS);
        }
        if !names.is_empty() {
            let names: Vec<_> = names.iter().map(|n| n.as_str()).collect();
            let _ = write!(
                text,
                "\n\nThese tools are not offered to you directly; only scripts can call them: {}.",
                names.join(", ")
            );
        }
        if !namespaces.is_empty() {
            text.push_str(
                "\n\nScripts can also call the tools of these namespaces; find them with `tools.search(query, {namespace})`:",
            );
            for (name, desc) in &namespaces {
                let _ = write!(text, "\n- `{name}`");
                if let Some(d) = desc {
                    let _ = write!(text, ": {d}");
                }
            }
        }
    }
    shown
}

pub(super) fn hidden_behind<'a>(
    offered: &[ToolSchema],
    code: Option<&'a CodeTool>,
    name: &str,
    code_only: bool,
) -> Option<&'a str> {
    code.filter(|c| offered.iter().any(|s| s.name.as_str() == &*c.name))
        .filter(|c| (c.exclusive || code_only) && !offered.iter().any(|s| s.name.as_str() == name))
        .map(|c| &*c.name)
}

/// The name of a model without its vendor and effort, in lower case.
pub(super) fn bare_model_name(model: &ModelRef) -> String {
    let id = model.as_str();
    let id = id.split_once('#').map_or(id, |(id, _)| id);
    let name = id.rsplit_once('/').map_or(id, |(_, name)| name);
    name.to_ascii_lowercase()
}

pub(super) fn binding_recorded(
    session: SessionId,
    message: MessageId,
    generation: ConfigGeneration,
    (system_sha256, tools_sha256): (String, String),
) -> Event {
    Event::TurnBindingRecorded {
        session,
        message,
        generation,
        system_sha256,
        tools_sha256,
    }
}
