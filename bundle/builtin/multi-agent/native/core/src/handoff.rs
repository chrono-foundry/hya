//! Terminal handoff generation over [`HostRuntime`] (ADR-0015).
//!
//! The terminal handoff is the only state an archived agent carries into its
//! next episode. Model-backed generation calls [`HostModelCaller::complete`];
//! any failure or absent model route falls back deterministically to a
//! projection-derived document flagged `degraded = true`.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::runtime_types::{HostRuntime, ModelCallRequest};
use hya_bus::{
    Message, MessageId, ModelRef, Part, PartId, PartProjection, Projection, Role, SessionId,
    TokenUsage, ToolPartState, UsagePurpose,
};
use serde_json::Value;

use crate::model::{HandoffProjection, ReportOutcome, TeamState};
use tokio_util::sync::CancellationToken;

/// Section structure of a terminal handoff document (ADR-0015).
pub const STATE_HANDOFF_TEMPLATE: &str = "\
Write a state handoff for an agent resuming this work in a fresh episode, \
under exactly these headings, keeping every heading even when its section is \
empty. Record only current state — never narrate how it came to be:

1. Goal - the task, in the parent's terms.
2. Current state - what exists and works right now.
3. Files and code - exact paths touched, and what changed or matters in each.
4. Decisions - choices in force, including what was ruled out.
5. Pending tasks - work explicitly requested and not yet done.
6. Next step - the single next action, or `none`.

Preserve exact file paths, identifiers, signatures, and command lines. Prefer \
terse bullets over paragraphs. The `[tool call: ...]` notes in the conversation \
are what the agent did, shortened, and older ones may be missing. Work that they \
or the agent's report show as done is not pending. You have no tools yourself; \
that says nothing about the agent.";

/// The tool that submits a member's report.
const REPORT_TOOL: &str = "report";

/// Characters of one tool call's arguments in the handoff request.
const TOOL_INPUT_CHARS: usize = 1_000;

/// Characters of one tool result in the handoff request.
const TOOL_RESULT_CHARS: usize = 2_000;

/// Characters of all tool notes in the handoff request (about 8,000 tokens).
const TOOL_NOTES_BUDGET: usize = 32_000;

/// Characters of the submitted report in the handoff request.
const REPORT_CHARS: usize = 16_000;

/// The member's previous handoff; an undecodable state counts as none, so
/// the next handoff degrades instead of failing the archive.
fn handoff_projection(projection: &Projection) -> Option<HandoffProjection> {
    TeamState::of(projection)
        .ok()?
        .handoff
        .map(std::sync::Arc::unwrap_or_clone)
}

/// Output token cap used when no explicit override is supplied.
pub const DEFAULT_HANDOFF_MAX_TOKENS: u32 = 4_096;

/// Read `summary_max_tokens` from the multi-agent bundle's config, at the
/// top level or under `compaction`. The existing environment override wins.
pub fn handoff_max_tokens(
    compaction: &serde_json::Value,
    env: impl Fn(&str) -> Option<String>,
) -> u32 {
    let section = compaction.get("compaction").unwrap_or(compaction);
    let configured = section
        .get("summary_max_tokens")
        .and_then(serde_json::Value::as_u64)
        .and_then(|tokens| u32::try_from(tokens).ok())
        .unwrap_or(DEFAULT_HANDOFF_MAX_TOKENS);
    env("HYA_COMPACTION_SUMMARY_MAX_TOKENS")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(configured)
}

/// Settings for generation of terminal handoff documents.
#[derive(Clone, Debug)]
pub struct TerminalHandoffOptions {
    /// Optional model override (uses runtime default when `None`).
    pub model: Option<ModelRef>,
    /// Optional system prompt override.
    pub system: Option<String>,
    /// Maximum output tokens for model-backed handoff generation.
    pub max_output_tokens: u32,
    /// The report that ends the episode, with its outcome.
    pub report: Option<(ReportOutcome, String)>,
}

impl Default for TerminalHandoffOptions {
    fn default() -> Self {
        Self {
            model: None,
            system: None,
            max_output_tokens: DEFAULT_HANDOFF_MAX_TOKENS,
            report: None,
        }
    }
}

/// Generated terminal handoff document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalHandoff {
    /// Monotonic episode generation anchoring on any prior handoff.
    pub generation: u32,
    /// Full six-section state document.
    pub doc: String,
    /// Whether deterministic projection fallback produced this document.
    pub degraded: bool,
    /// Serving model and usage of the handoff's model call, billed to the
    /// member session as `compaction` usage.
    pub usage: Option<(ModelRef, TokenUsage)>,
}

/// Build the request message vector for model-backed terminal handoff generation:
/// the transcript plus one trailing prompt anchored on `previous_summary` and
/// the submitted `report`.
#[must_use]
pub fn build_handoff_messages(
    messages: &[Message],
    previous_summary: Option<&str>,
    report: Option<&(ReportOutcome, String)>,
) -> Vec<Message> {
    let mut prompt = String::new();
    if let Some(previous) = previous_summary.filter(|s| !s.trim().is_empty()) {
        let _ = write!(
            prompt,
            "<previous-summary>\n{previous}\n</previous-summary>\n\n"
        );
    }
    if let Some((outcome, report)) = report {
        let _ = write!(
            prompt,
            "<submitted-report outcome=\"{}\">\n{}\n</submitted-report>\n\n",
            outcome.as_str(),
            clip_middle(report.trim(), REPORT_CHARS)
        );
    }
    let _ = write!(prompt, "{STATE_HANDOFF_TEMPLATE}");
    let mut out = messages.to_vec();
    out.push(Message::User {
        id: MessageId::new(),
        parts: vec![Part::Text {
            id: PartId::new(),
            text: prompt,
        }],
    });
    out
}

/// Deterministic fallback handoff document, derived from the projection and the
/// submitted `report`.
#[must_use]
pub fn degraded_handoff_doc(
    projection: Option<&Projection>,
    unread: &[String],
    report: Option<&(ReportOutcome, String)>,
) -> String {
    let texts: Vec<(Role, String)> = projection
        .map(|proj| {
            proj.session
                .messages
                .iter()
                .map(|message| {
                    let text = message
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            PartProjection::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>();
                    (message.role, text)
                })
                .filter(|(_, text)| !text.trim().is_empty())
                .collect()
        })
        .unwrap_or_default();

    let carry = |number: u8, title: &str| {
        let Some(previous) = projection.and_then(handoff_projection) else {
            return "unknown".to_string();
        };
        let prefix = format!("{number}. ");
        let next = format!("\n{}. ", number + 1);
        // The sections before this one can hold numbered lists of their own. A
        // model may decorate the title.
        let heading = previous.doc.find(&format!("{prefix}{title}"));
        let Some(start) = heading.or_else(|| previous.doc.find(&prefix)) else {
            return "unknown".to_string();
        };
        let section = previous.doc[start..]
            .split(&next)
            .next()
            .unwrap_or_default();
        let content = section
            .split_once(" - ")
            .map_or(section, |(_, text)| text)
            .trim();
        format!("(from generation {}) {content}", previous.generation)
    };

    let files = carry(3, "Files and code");
    let decisions = carry(4, "Decisions");
    let goal = texts
        .iter()
        .find(|(role, _)| *role == Role::User)
        .map(|(_, text)| text.as_str())
        .or_else(|| unread.first().map(String::as_str))
        .unwrap_or("no work requested in this episode");
    let current = report
        .map(|(_, report)| report.as_str())
        .or_else(|| {
            texts
                .iter()
                .rev()
                .find(|(role, _)| *role == Role::Assistant)
                .map(|(_, text)| text.as_str())
        })
        .unwrap_or("no work done in this episode");
    let pending_owned;
    let pending = if unread.is_empty() && matches!(report, Some((ReportOutcome::Done, _))) {
        "none"
    } else if unread.is_empty() {
        texts
            .iter()
            .rev()
            .find(|(role, _)| *role == Role::User)
            .map_or("none", |(_, text)| text.as_str())
    } else {
        pending_owned = unread.join("\n");
        pending_owned.as_str()
    };

    format!(
        "1. Goal - {goal}\n2. Current state - {current}\n3. Files and code - {files}\n4. Decisions - {decisions}\n5. Pending tasks - {pending}\n6. Next step - none\n"
    )
}

/// Convert projected messages into wire [`Message`]s for handoff calls: their
/// text verbatim, and the tool calls as notes within [`TOOL_NOTES_BUDGET`].
///
/// The notes are plain text because the call offers no tools, and providers
/// refuse tool parts without them.
fn projection_to_messages(projection: &Projection) -> Vec<Message> {
    let mut budget = TOOL_NOTES_BUDGET;
    let mut messages: Vec<Message> = projection
        .session
        .messages
        .iter()
        // The latest calls say most about the current state.
        .rev()
        .filter_map(|msg| {
            let mut segments: Vec<Cow<'_, str>> = msg
                .parts
                .iter()
                .rev()
                .filter_map(|part| match part {
                    PartProjection::Text { text, .. } if !text.trim().is_empty() => {
                        Some(Cow::Borrowed(text.as_str()))
                    }
                    // The request carries the report itself.
                    PartProjection::Tool { name, .. } if name.as_str() == REPORT_TOOL => None,
                    PartProjection::Tool { name, state, .. } => {
                        tool_note(name.as_str(), state, &mut budget).map(Cow::Owned)
                    }
                    _ => None,
                })
                .collect();
            if segments.is_empty() {
                return None;
            }
            segments.reverse();
            let part = Part::Text {
                id: PartId::new(),
                text: segments.join("\n"),
            };
            match msg.role {
                Role::User => Some(Message::User {
                    id: msg.id,
                    parts: vec![part],
                }),
                Role::Assistant => Some(Message::Assistant {
                    id: msg.id,
                    agent: msg
                        .agent
                        .clone()
                        .unwrap_or_else(|| hya_bus::AgentName::new("hya-task")),
                    model: msg
                        .model
                        .clone()
                        .unwrap_or_else(|| hya_bus::ModelRef::new("unknown/model")),
                    parts: vec![part],
                    last_step_start: None,
                    last_round: None,
                    finish: None,
                    tokens: None,
                }),
                Role::System => None,
            }
        })
        .collect();
    messages.reverse();
    messages
}

/// One tool call and its result, or `None` once `budget` is spent.
fn tool_note(name: &str, state: &ToolPartState, budget: &mut usize) -> Option<String> {
    let (input, status, result) = match state {
        ToolPartState::Completed { input, output, .. } => {
            let output = match output {
                Value::Null => String::new(),
                Value::String(text) => text.clone(),
                output => output["output"]
                    .as_str()
                    .map_or_else(|| output.to_string(), str::to_owned),
            };
            (input, "ok", output)
        }
        ToolPartState::Error { input, message, .. } => (input, "failed", message.clone()),
        ToolPartState::Pending { input } | ToolPartState::Running { input } => {
            (input, "unfinished", String::new())
        }
    };
    let input = input.to_string();
    let input = clip_middle(&input, TOOL_INPUT_CHARS);
    let result = clip_middle(result.trim(), TOOL_RESULT_CHARS);
    let mut note = match input.as_ref() {
        "null" => format!("[tool call: {name}, {status}]"),
        input => format!("[tool call: {name} {input}, {status}]"),
    };
    if !result.is_empty() {
        let _ = write!(note, "\n{result}\n[end of tool result]");
    }
    let left = budget.checked_sub(note.chars().count());
    // Older calls than the first that does not fit are left out as well.
    *budget = left.unwrap_or(0);
    left.map(|_| note)
}

/// `text` within `max` characters, cut in the middle: a file is identified by
/// its start, and a command says how it ended last.
fn clip_middle(text: &str, max: usize) -> Cow<'_, str> {
    let count = text.chars().count();
    if count <= max {
        return Cow::Borrowed(text);
    }
    let at = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    let (head, tail) = (at(max / 2), at(count - max / 2));
    Cow::Owned(format!(
        "{}\n[{} characters omitted]\n{}",
        &text[..head],
        count - max / 2 * 2,
        &text[tail..]
    ))
}

/// Collect unread incoming mail for `session` from its team root projection.
async fn unread_handoff_mail(runtime: &dyn HostRuntime, session: SessionId) -> Vec<String> {
    let Ok(root) = crate::service::team_root(runtime, session).await else {
        return Vec::new();
    };
    let Ok(projection) = runtime.session_store().read_projection(root).await else {
        return Vec::new();
    };
    let Ok(team) = TeamState::of(&projection) else {
        return Vec::new();
    };
    let Some(entry) = team.roster.values().find(|entry| entry.session == session) else {
        return Vec::new();
    };
    team.unread(&entry.handle, team.cursor(&entry.handle))
        .map(|mail| format!("[mail from {}] {}", mail.from, mail.body))
        .collect()
}

/// Generate a terminal handoff via [`HostModelCaller::complete`], falling back
/// deterministically to [`degraded_handoff_doc`] on any error.
pub async fn generate_terminal_handoff(
    runtime: &dyn HostRuntime,
    session: SessionId,
    options: TerminalHandoffOptions,
    cancel: CancellationToken,
) -> TerminalHandoff {
    let store = runtime.session_store();
    let projection = match store.read_transcript(session).await {
        // One message can hold more tool output than the host sends at once.
        Err(_) => store.read_projection(session).await,
        projection => projection,
    };
    let Ok(projection) = projection else {
        return TerminalHandoff {
            generation: 1,
            doc: degraded_handoff_doc(None, &[], options.report.as_ref()),
            degraded: true,
            usage: None,
        };
    };
    let previous = handoff_projection(&projection);
    let generation = previous
        .as_ref()
        .map_or(1, |handoff| handoff.generation.saturating_add(1));
    let previous_doc = previous.map(|handoff| handoff.doc);
    let transcript = projection_to_messages(&projection);
    let request = ModelCallRequest {
        model: options.model.or_else(|| projection.session.model.clone()),
        system: options.system,
        messages: build_handoff_messages(
            &transcript,
            previous_doc.as_deref(),
            options.report.as_ref(),
        ),
        tools: Vec::new(),
        temperature: Some(0.0),
        max_tokens: Some(options.max_output_tokens),
        reasoning_effort: None,
        json_schema: None,
        purpose: Some(UsagePurpose::Compaction),
    };
    let reply = runtime.model_caller().complete(request, cancel).await.ok();
    let usage = reply
        .as_ref()
        .and_then(|reply| Some((reply.model.clone(), reply.usage?)));
    if let Some(reply) = reply
        && !reply.text.trim().is_empty()
    {
        return TerminalHandoff {
            generation,
            doc: reply.text,
            degraded: false,
            usage,
        };
    }
    let unread = unread_handoff_mail(runtime, session).await;
    TerminalHandoff {
        generation,
        doc: degraded_handoff_doc(Some(&projection), &unread, options.report.as_ref()),
        degraded: true,
        usage,
    }
}

/// Deterministic degraded terminal handoff that never invokes a model route.
pub async fn degraded_terminal_handoff(
    runtime: &dyn HostRuntime,
    session: SessionId,
    report: Option<&(ReportOutcome, String)>,
) -> TerminalHandoff {
    match runtime.session_store().read_projection(session).await {
        Ok(projection) => {
            let generation = handoff_projection(&projection)
                .map_or(1, |handoff| handoff.generation.saturating_add(1));
            let unread = unread_handoff_mail(runtime, session).await;
            TerminalHandoff {
                generation,
                doc: degraded_handoff_doc(Some(&projection), &unread, report),
                degraded: true,
                usage: None,
            }
        }
        Err(_) => TerminalHandoff {
            generation: 1,
            doc: degraded_handoff_doc(None, &[], report),
            degraded: true,
            usage: None,
        },
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    #[test]
    fn the_handoff_cap_comes_from_the_compaction_config_and_the_env_wins() {
        let none = |_: &str| None;
        assert_eq!(
            handoff_max_tokens(&serde_json::Value::Null, none),
            DEFAULT_HANDOFF_MAX_TOKENS
        );
        let nested = serde_json::json!({ "compaction": { "summary_max_tokens": 1500 } });
        assert_eq!(handoff_max_tokens(&nested, none), 1500);
        let flat = serde_json::json!({ "summary_max_tokens": 900, "keep_recent": 4 });
        assert_eq!(handoff_max_tokens(&flat, none), 900);
        let env = |value: &'static str| {
            move |name: &str| {
                (name == "HYA_COMPACTION_SUMMARY_MAX_TOKENS").then(|| value.to_owned())
            }
        };
        assert_eq!(handoff_max_tokens(&nested, env(" 2000 ")), 2000);
        assert_eq!(handoff_max_tokens(&nested, env("lots")), 1500);
    }
}
