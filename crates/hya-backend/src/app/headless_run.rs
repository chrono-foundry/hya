//! The lead of a headless root run (`exec`) must not end the run while
//! it still has work in flight. Nobody is there to answer a turn that stops
//! early: when the lead's turn ends on its own with pending work a bundle
//! names at `run.headless` (live subagents, unread mail), or a last message
//! that announces a next step it did not take, the run gives it another turn
//! with a harness notice naming what is left, until a turn ends with none.
//! In a budgeted run the deadline bounds this: past the grace no turn starts,
//! and in the final window one ignored notice ends the run.

use crate::core_kernel::CoreError;
use crate::engine::{AdmittedTurn, AgentSpec, SessionEngine};
use crate::tool::deadline::{RunDeadline, Stage};
use crate::tool::host_runtime::{HeadlessRunPhase, TurnStart};
use anyhow::Context as _;
use hya_native_v3_wire::domain::{
    FinishReason, MessageId, PartProjection, Projection, Role, SessionId,
};
use tokio_util::sync::CancellationToken;

/// Notice turns in a row that may end with the same pending work and no tool
/// call before the run ends anyway: a model can ignore the notice.
const MAX_IGNORED_NOTICES: u32 = 2;
/// Notices a run without a time budget may inject: a lead that keeps doing a
/// little and stopping again is otherwise unbounded. A budget bounds it.
const MAX_NOTICES_WITHOUT_BUDGET: u32 = 12;
/// Longest final paragraph the narration rule still reads as an announcement.
const MAX_ANNOUNCEMENT_CHARS: usize = 400;
/// Characters of the announcing paragraph quoted back in the notice.
const QUOTE_CHARS: usize = 200;

/// Admit the prompt under the lead's turn claim and run the headless lead
/// through its continuation notices. A `cancel` (or drain) while the claim
/// waits for another turn admits nothing and ends the run `Cancelled`.
///
/// # Errors
/// Returns an error if prompt admission, a deadline notice, or the turn fails.
pub(crate) async fn run_headless_lead(
    engine: &SessionEngine,
    session: SessionId,
    agent: &AgentSpec,
    cancel: CancellationToken,
    prompt: String,
) -> anyhow::Result<FinishReason> {
    let Some(prompt) = engine
        .admit_turn(session, TurnStart::Always, &cancel, async {
            engine.admit_user_prompt(session, prompt).await.map(Some)
        })
        .await
        .context("admit prompt")?
    else {
        return Ok(FinishReason::Cancelled);
    };
    if let Some(deadline) = crate::tool::deadline::current() {
        engine
            .inject_system_message(session, deadline.opening())
            .await
            .context("announce the time budget")?;
    }
    engine
        .headless_run_lines(session, HeadlessRunPhase::Start)
        .await;
    let finish = run_lead(engine, session, agent, cancel, prompt).await;
    engine
        .headless_run_lines(session, HeadlessRunPhase::End)
        .await;
    finish.context("run turn")
}

/// Run the lead's turn, then one more turn per notice while it ends with
/// [`Pending`] work (bounded by [`MAX_IGNORED_NOTICES`], and by `deadline`
/// or else [`MAX_NOTICES_WITHOUT_BUDGET`]). Returns the last turn's finish;
/// a cancelled or failed turn ends the run at once.
async fn run_lead(
    engine: &SessionEngine,
    session: SessionId,
    agent: &AgentSpec,
    cancel: CancellationToken,
    initial_prompt: AdmittedTurn,
) -> Result<FinishReason, CoreError> {
    let (mut ignored, mut notices) = (0u32, 0u32);
    let mut last_notice: Option<MessageId> = None;
    let mut initial_prompt = Some(initial_prompt);
    let mut completion_checked = false;
    let mut ran_known_tool = false;
    let deadline = crate::tool::deadline::current();
    loop {
        let finish = engine
            .run_headless_lead_turn(
                session,
                agent,
                cancel.clone(),
                initial_prompt.take(),
                &mut ran_known_tool,
            )
            .await?;
        if !matches!(finish, FinishReason::Stop | FinishReason::Length) {
            return Ok(finish);
        }
        let stage = deadline.map_or(Stage::Normal, RunDeadline::stage);
        if stage == Stage::Over {
            return Ok(finish);
        }
        let lines = engine
            .headless_run_lines(session, HeadlessRunPhase::TurnEnded { finish })
            .await;
        let projection = engine.read_projection_shared(session).await?;
        let pending = Pending::of(&projection, finish, lines);
        if pending.is_empty() {
            if !completion_checked
                && deadline.is_some_and(|d| d.remaining() > 2 * d.final_window())
                && ran_known_tool
                && !projection.session.messages.iter().any(|row| {
                    row.role == Role::System
                        && row.parts.iter().any(|part| {
                            matches!(part, PartProjection::Text { text, .. }
                        if crate::core_kernel::kernel::is_completion_check(text))
                        })
                })
                && !cancel.is_cancelled()
            {
                completion_checked = true;
                engine
                    .inject_system_message(
                        session,
                        crate::core_kernel::kernel::COMPLETION_CHECK.to_string(),
                    )
                    .await?;
                ignored = 0;
                last_notice = None;
                continue;
            }
            return Ok(finish);
        }
        if let Some(notice) = last_notice {
            if called_any_tool(&projection, notice) {
                ignored = 0;
            } else {
                ignored += 1;
            }
            let allowed = if stage == Stage::Final {
                1
            } else {
                MAX_IGNORED_NOTICES
            };
            if ignored >= allowed {
                return Ok(finish);
            }
        }
        if deadline.is_none() && notices >= MAX_NOTICES_WITHOUT_BUDGET {
            return Ok(finish);
        }
        notices += 1;
        let time = deadline.and_then(|deadline| {
            deadline
                .take_notice(session)
                .map(|stage| deadline.notice(stage, None))
        });
        let notice = pending.notice(time.as_deref());
        drop(projection);
        last_notice = Some(engine.inject_system_message(session, notice).await?);
    }
}

/// Why a lead turn that ended on its own must not end the run yet.
struct Pending {
    /// `run.headless` lines of the bundles, in order.
    work: Vec<String>,
    narration: Option<Narration>,
}

/// The last step answered in text that leaves its work unfinished.
#[derive(Debug, PartialEq, Eq)]
enum Narration {
    /// The output hit the length limit.
    Truncated,
    /// The final paragraph announces a step it did not take (quoted).
    Announces(String),
    /// A tool call escaped into text, so no tool executed it.
    MalformedToolMarkup(String),
    /// Internal compaction prose escaped as the final answer.
    SpuriousSummary,
    /// No text and no tool call: nothing was delivered.
    Empty,
}

impl Pending {
    fn of(projection: &Projection, finish: FinishReason, work: Vec<String>) -> Self {
        Self {
            work,
            narration: narration(projection, finish),
        }
    }

    fn is_empty(&self) -> bool {
        self.work.is_empty() && self.narration.is_none()
    }

    /// One notice listing every reason, the bundles' pending work first,
    /// after the deadline notice `time` of a late stage.
    fn notice(&self, time: Option<&str>) -> String {
        let mut notice = String::new();
        if let Some(time) = time {
            notice.push_str(time);
            notice.push_str("\n\n");
        }
        notice.push_str("HEADLESS RUN — your turn ended, but the run is not finished:\n");
        for line in &self.work {
            notice.push_str(line);
            notice.push('\n');
        }
        match &self.narration {
            Some(Narration::Announces(quote)) => notice.push_str(&format!(
                "Your last message announced a next step without taking it: \"{quote}\"\n  → Take that step now with a tool call.\n"
            )),
            Some(Narration::Truncated) => notice.push_str(
                "Your last message was cut off at the output limit.\n  → Continue with a tool call.\n",
            ),
            Some(Narration::MalformedToolMarkup(marker)) => notice.push_str(&format!(
                "Your last message emitted raw tool-call markup ({marker}) in plain text instead of a structured tool call, so no tool was executed.\n  → Re-issue the intended tool call now using the tool-calling interface (do not write XML/DSML tags in text).\n"
            )),
            Some(Narration::SpuriousSummary) => notice.push_str(
                "Your last message emitted an internal <summary> block instead of executing the next step or delivering a user-facing completion report.\n  → Continue any remaining work with a tool call, or deliver your normal final answer.\n",
            ),
            Some(Narration::Empty) => notice.push_str(
                "Your last response was empty: no text and no tool call.\n  → Continue the remaining work with a tool call, or deliver your final answer.\n",
            ),
            None => {}
        }
        notice.push_str(
            "The process exits when a turn ends with none of the above. If the task is complete, say so in one final message and end your turn.",
        );
        notice
    }
}

fn narration(projection: &Projection, finish: FinishReason) -> Option<Narration> {
    if finish == FinishReason::Length {
        return Some(Narration::Truncated);
    }
    let text = final_step_text(projection)?;
    if text.trim().is_empty() {
        return Some(Narration::Empty);
    }
    if let Some(marker) = malformed_tool_markup(&text) {
        return Some(Narration::MalformedToolMarkup(marker));
    }
    if text.trim_end().ends_with("</summary>")
        && text.contains("<analysis>")
        && text.contains("<summary>")
    {
        return Some(Narration::SpuriousSummary);
    }
    announces_next_step(&text).then(|| {
        let paragraph = last_paragraph(text.trim_end());
        let mut quote: String = paragraph.chars().take(QUOTE_CHARS).collect();
        if paragraph.chars().count() > QUOTE_CHARS {
            quote.push('…');
        }
        Narration::Announces(quote)
    })
}

/// Only a tool-free last step is eligible for text continuation checks.
/// One assistant message spans all steps of a turn.
fn final_step_text(projection: &Projection) -> Option<String> {
    let message = projection
        .session
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)?;
    let parts = &message.parts[message.last_step_start.unwrap_or(0)..];
    if parts
        .iter()
        .any(|part| matches!(part, PartProjection::Tool { .. }))
    {
        return None;
    }
    let text = parts
        .iter()
        .filter_map(|part| match part {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(text)
}

/// Ignore code examples; a result suffix can belong to a long parameter
/// whose opening lies well before the tail window.
fn malformed_tool_markup(text: &str) -> Option<String> {
    let outside = outside_closed_code(text).to_lowercase();
    if outside.contains("｜dsml｜") {
        return Some("DSML".into());
    }
    let tail: String = outside
        .trim_end()
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    for marker in ["</invoke>", "</tool_call>", "</function_calls>"] {
        if tail.ends_with(marker) {
            return Some(marker.into());
        }
    }
    if let Some(prefix) = tail.strip_suffix("calls>") {
        // An angle bracket after a word is a generic type, e.g. Vec<Calls>.
        let prefix = prefix.strip_suffix('<').unwrap_or(prefix);
        if prefix
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
        {
            return Some("calls>".into());
        }
    }
    (outside.contains("<parameter ") && tail.ends_with("</result>"))
        .then(|| "<parameter …></result>".into())
}

/// Blank only closed Markdown fences and matched inline backtick spans.
/// Preserve byte offsets while blanking, including non-ASCII examples.
fn outside_closed_code(text: &str) -> String {
    let mut outside = text.to_string();
    let mut open = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let delimiter = trimmed.chars().next().unwrap_or(' ');
        if matches!(delimiter, '`' | '~') {
            let width = trimmed.chars().take_while(|c| *c == delimiter).count();
            if width >= 3 {
                match open {
                    None if delimiter != '`' || !trimmed[width..].contains('`') => {
                        open = Some((offset, delimiter, width));
                    }
                    Some((start, fence, opening_width))
                        if delimiter == fence
                            && width >= opening_width
                            && trimmed[width..].trim().is_empty() =>
                    {
                        let end = offset + line.len();
                        outside.replace_range(start..end, &" ".repeat(end - start));
                        open = None;
                    }
                    _ => {}
                }
            }
        }
        offset += line.len();
    }
    // An unclosed fence is unfinished output, not an inline code span.
    let inline_end = open.map_or(text.len(), |(start, _, _)| start);
    let mut at = 0;
    while at < inline_end {
        if outside.as_bytes()[at] != b'`' {
            at += 1;
            continue;
        }
        let width = outside.as_bytes()[at..inline_end]
            .iter()
            .take_while(|c| **c == b'`')
            .count();
        let mut end = at + width;
        let mut close = None;
        while end < inline_end {
            if outside.as_bytes()[end] == b'`' {
                let closing_width = outside.as_bytes()[end..inline_end]
                    .iter()
                    .take_while(|c| **c == b'`')
                    .count();
                if closing_width == width {
                    close = Some(end + width);
                    break;
                }
                end += closing_width;
            } else {
                end += 1;
            }
        }
        if let Some(end) = close {
            outside.replace_range(at..end, &" ".repeat(end - at));
            at = end;
        } else {
            at += width;
        }
    }
    outside
}

/// Clause openings that announce the speaker's own next action.
const LEADS: &[&str] = &[
    "now let me",
    "now i'll",
    "now i will",
    "now verify",
    "now check",
    "now run",
    "now write",
    "now test",
    "next, let me",
    "next let me",
    "next i'll",
    "let me ",
    "i'll now",
    "i will now",
    "i'll start by ",
    "i will start by ",
    "i'll begin by ",
    "i will begin by ",
    "i'll first ",
    "i will first ",
    "first, i'll ",
    "first i'll ",
    "first, i will ",
    "first i will ",
    "first, let me ",
    "first let me ",
    "next i will ",
    "next, i'll ",
    "next, i will ",
    "let's start by ",
    "let's begin by ",
    "先让我",
    "我先来",
    "我先看",
    "我先查",
    "我先检查",
    "我先读",
    "我先运行",
    "现在我来",
    "现在我",
    "现在来",
    "接下来我",
    "接下来",
    "下面我",
    "我来",
    "我现在",
    "然后我",
];
/// Openings that match a lead but hand the turn back to the user.
const NOT_LEADS: &[&str] = &["let me know", "如需", "如果需要"];

/// Whether a final text promises work it does not contain. Reads the raw
/// text: a reply ending in a fenced block after "…one per line:" is complete.
/// Tuned for precision on recorded runs (no hit on a passing trial).
fn announces_next_step(text: &str) -> bool {
    let text = text.trim_end();
    let paragraph = last_paragraph(text);
    if paragraph.ends_with(':') || paragraph.ends_with('：') {
        return true;
    }
    if paragraph.chars().count() > MAX_ANNOUNCEMENT_CHARS {
        return false;
    }
    let Some(sentence) = last_sentence(paragraph) else {
        return false;
    };
    clauses(sentence).any(|clause| {
        let clause = clause.trim_start().to_lowercase().replace('\u{2019}', "'");
        LEADS.iter().any(|lead| clause.starts_with(lead))
            && !NOT_LEADS.iter().any(|not| clause.starts_with(not))
    })
}

fn last_paragraph(text: &str) -> &str {
    text.rsplit("\n\n")
        .map(str::trim)
        .find(|paragraph| {
            !paragraph.is_empty()
                && !paragraph
                    .chars()
                    .all(|c| c.is_whitespace() || matches!(c, '-' | '_' | '*' | '─' | '━'))
        })
        .unwrap_or("")
}

/// The last non-empty sentence: ASCII `.!?` end one before whitespace,
/// CJK `。！？` end one anywhere.
fn last_sentence(paragraph: &str) -> Option<&str> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut chars = paragraph.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let end = match c {
            '。' | '！' | '？' => true,
            '.' | '!' | '?' => chars.peek().is_none_or(|(_, next)| next.is_whitespace()),
            _ => false,
        };
        if end {
            let next = at + c.len_utf8();
            sentences.push(&paragraph[start..next]);
            start = next;
        }
    }
    sentences.push(&paragraph[start..]);
    sentences.into_iter().rev().map(str::trim).find(|sentence| {
        !sentence
            .trim_end_matches(['.', '!', '?', '。', '！', '？'])
            .is_empty()
    })
}

fn clauses(sentence: &str) -> impl Iterator<Item = &str> {
    sentence.split("**").flat_map(|part| {
        std::iter::once(part).chain(
            part.match_indices(['，', ',', '；', ';', '…', '—'])
                .map(|(at, delimiter)| &part[at + delimiter.len()..]),
        )
    })
}

/// Whether any message after the `since` notice calls a tool: the one signal
/// of acting on a notice shared by every pending reason.
fn called_any_tool(projection: &Projection, since: MessageId) -> bool {
    let messages = &projection.session.messages;
    messages
        .iter()
        .position(|message| message.id == since)
        .is_some_and(|at| {
            messages[at + 1..].iter().any(|message| {
                message
                    .parts
                    .iter()
                    .any(|part| matches!(part, PartProjection::Tool { .. }))
            })
        })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::{
        MessageProjection, PartId, TodoItem, TodoStatus, ToolCallId, ToolName, ToolPartState,
    };

    fn text(text: &str) -> PartProjection {
        PartProjection::Text {
            id: PartId::new(),
            text: text.to_string(),
        }
    }

    fn tool(name: &str) -> PartProjection {
        PartProjection::Tool {
            id: PartId::new(),
            call: ToolCallId::new(),
            name: ToolName::new(name),
            state: ToolPartState::Running {
                input: serde_json::json!({}),
            },
            eviction_notice: None,
            provider_data: None,
        }
    }

    fn message(role: Role, parts: Vec<PartProjection>) -> MessageProjection {
        serde_json::from_value::<MessageProjection>(serde_json::json!({
            "id": MessageId::new(),
            "role": role,
            "finish": null,
            "parts": [],
        }))
        .map(|mut message| {
            message.parts = parts;
            message
        })
        .expect("message fixture")
    }

    fn with_messages(messages: Vec<MessageProjection>) -> Projection {
        let mut projection = Projection::default();
        projection.session.messages = messages;
        projection
    }

    fn todo(id: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: id.to_string(),
            content: format!("item {id}"),
            status,
        }
    }

    #[test]
    fn narration_announcements_steps_truncation_empty_and_spurious_summary() {
        for announcing in [
            "I'll start by examining the config file.",
            "I’ll start by reading config.yaml.",
            "I will begin by running tests.",
            "First, I'll check the logs.",
            "我先查看配置文件。",
            "Line-length issues are pre-existing. Now let me look at the docs:",
            "下一步：",
            "LMDB 已构建，数据正确。现在我来检查 solver 生命周期。",
            "Found it: N=208 worked by coincidence. Let me fix.",
            "All edits are in, **now let me** run the checks.",
            "Now let me check:\n\n---\n\n______",
        ] {
            assert!(announces_next_step(announcing), "{announcing}");
        }
        let long = format!("{} Let me run the tests.", "word ".repeat(100));
        for complete in [
            "我先后运行了单元测试和集成测试，全部通过。",
            "I started by examining the config file and wrote the output.",
            "First, I checked the logs; all tests pass.",
            "Let me know if you need anything else.",
            "如需调整请告诉我。",
            "Changed files:\n- a.rs\n- b.rs",
            "Done.\n\n---",
            "",
            "The best moves are in /app/move.txt:\n\n```\ne2e4\n```",
            long.as_str(),
        ] {
            assert!(!announces_next_step(complete), "{complete:?}");
        }

        // Only a tool-free final step counts; reasoning-only final step does not reuse prior text.
        let mut proj = with_messages(vec![
            message(Role::User, vec![text("do it")]),
            message(
                Role::Assistant,
                vec![text("Now let me check:"), tool("bash")],
            ),
        ]);
        let id = proj.session.messages[1].id;
        apply_step(&mut proj, id, 1);
        proj.session.messages[1]
            .parts
            .extend([text("Done."), text("Changed files: a.txt.")]);
        assert_eq!(
            final_step_text(&proj).as_deref(),
            Some("Done.\nChanged files: a.txt.")
        );
        assert_eq!(narration(&proj, FinishReason::Stop), None);

        let mut reasoning_only =
            with_messages(vec![message(Role::Assistant, vec![text("Now verify:")])]);
        let rid = reasoning_only.session.messages[0].id;
        apply_step(&mut reasoning_only, rid, 1);
        reasoning_only.session.messages[0]
            .parts
            .push(PartProjection::Reasoning {
                id: PartId::new(),
                text: "thinking".into(),
                reason: None,
                provider_data: None,
            });
        assert_eq!(
            narration(&reasoning_only, FinishReason::Stop),
            Some(Narration::Empty)
        );
        assert_eq!(
            narration(
                &with_messages(vec![message(
                    Role::Assistant,
                    vec![tool("bash"), text("</invoke>")]
                )]),
                FinishReason::Stop
            ),
            None
        );

        // Truncated, empty, spurious summary, and progress detection.
        assert_eq!(
            narration(
                &with_messages(vec![message(Role::Assistant, vec![text("All good.")])]),
                FinishReason::Length
            ),
            Some(Narration::Truncated)
        );
        for parts in [vec![], vec![text("")], vec![text(" \n")]] {
            assert_eq!(
                narration(
                    &with_messages(vec![message(Role::Assistant, parts)]),
                    FinishReason::Stop
                ),
                Some(Narration::Empty)
            );
        }
        assert_eq!(
            narration(
                &with_messages(vec![message(
                    Role::Assistant,
                    vec![text(
                        "<analysis>Remaining work</analysis>\n<summary>Continue.</summary>  "
                    )],
                )]),
                FinishReason::Stop,
            ),
            Some(Narration::SpuriousSummary)
        );
        assert_eq!(
            narration(
                &with_messages(vec![message(
                    Role::Assistant,
                    vec![text("<summary>Result.</summary>")]
                )]),
                FinishReason::Stop
            ),
            None
        );

        let notice = message(Role::System, vec![text("HEADLESS RUN")]);
        let nid = notice.id;
        assert!(called_any_tool(
            &with_messages(vec![
                notice.clone(),
                message(Role::Assistant, vec![tool("bash"), text("ok")])
            ]),
            nid
        ));
        assert!(!called_any_tool(
            &with_messages(vec![
                message(Role::Assistant, vec![tool("bash")]),
                notice,
                message(Role::Assistant, vec![text("ok")])
            ]),
            nid
        ));
    }

    #[test]
    fn dsml_and_xml_tool_markup_leak_matrix() {
        let long_xml = format!(
            "<result><name>write</name><parameter name=\"content\">{}</parameter></result>",
            "多行内容\n".repeat(200)
        );
        for leak in [
            "｜DSML｜ calls>",
            "</｜DSML｜ invoke>",
            "<｜dsml｜ invoke>",
            "<result><name>bash</name><parameter name=\"command\">pwd</parameter></result>",
            "<invoke>pwd</invoke>",
            "<tool_call>pwd</tool_call>",
            "<function_calls>pwd</function_calls>",
            "calls>",
            "```xml\n｜DSML｜ calls>",
            "~~~xml\n</invoke>",
            "`<parameter name=\"command\">pwd</result>",
            "<tool_calls>",
            "</tool_calls>",
            " calls>",
            "<calls>",
            "```safe```\n</tool_call>",
            long_xml.as_str(),
        ] {
            assert!(
                matches!(
                    narration(
                        &with_messages(vec![message(Role::Assistant, vec![text(leak)])]),
                        FinishReason::Stop
                    ),
                    Some(Narration::MalformedToolMarkup(_))
                ),
                "{leak}"
            );
        }
        for safe in [
            "Example:\n```xml\n｜DSML｜ calls>\n</｜DSML｜ invoke>\n```\nDone.",
            "Example:\n~~~xml\n｜DSML｜ calls>\n~~~\nDone.",
            "Example:\n~~~xml\n<parameter name=\"x\">value</result>\n~~~\nDone.",
            "Used `｜DSML｜ calls>` and ``</｜DSML｜ invoke>`` as examples.",
            "The tags are `<parameter name=\"x\">` and `</result>`.",
            "Example `<parameter name=\"x\">value` ends with </result>",
            "Vec<Calls> syscalls> callbacks> Unicode字calls>",
            "<parameter name=\"x\">value</result>\n\nDone. The format is documented.",
            "```foo```\n\n```\n<parameter name=\"x\">example</result>\n```\n\nDone.",
            "Ran it via a tool call instead of DSML markup.",
        ] {
            assert_eq!(malformed_tool_markup(safe), None, "{safe}");
        }
        assert_eq!(
            narration(
                &with_messages(vec![message(
                    Role::Assistant,
                    vec![text("｜DSML｜ calls>"), tool("bash")]
                )]),
                FinishReason::Stop
            ),
            None
        );
        let notice = Pending::of(
            &with_messages(vec![message(
                Role::Assistant,
                vec![text("｜DSML｜ calls>")],
            )]),
            FinishReason::Stop,
            Vec::new(),
        )
        .notice(None);
        assert!(notice.contains("(DSML)") && !notice.contains("｜DSML｜"));
    }

    #[test]
    fn pending_holds_for_bundle_work_but_not_open_todos() {
        let line = "Your inbox has 1 unread message(s).\n  → Read and integrate the new mail before completing the run.";
        let idle = Projection::default();
        let pending = Pending::of(&idle, FinishReason::Stop, vec![line.into()]);
        assert!(!pending.is_empty());
        assert!(pending.notice(None).contains("1 unread message"));
        assert!(Pending::of(&idle, FinishReason::Stop, Vec::new()).is_empty());

        // Open todos do not hold runs open.
        let mut p4 = with_messages(vec![message(
            Role::Assistant,
            vec![text("Now let me run it:")],
        )]);
        p4.session.todos = Some(vec![todo("3", TodoStatus::Pending)]);
        let notice = Pending::of(&p4, FinishReason::Stop, Vec::new()).notice(None);
        assert!(
            notice.starts_with("HEADLESS RUN")
                && notice.contains("\"Now let me run it:\"")
                && !notice.contains("todo")
        );
    }

    /// U10: replay over the final texts of passing recorded trials (`testdata/final_texts.jsonl`).
    #[test]
    fn u10_recorded_passing_trials_hit_only_real_announcements() {
        const REVIEWED: &[&str] = &[
            "hf-model-inference__8VgFzpc",
            "filter-js-from-html__DCN2Crn",
            "circuit-fibsqrt__NWKfq2H",
            "fix-git__FQXnjv8",
            "kv-store-grpc__eNbzmBn",
            "kv-store-grpc__46b88ds",
            "merge-diff-arc-agi-task__KLnZG3a",
            "model-extraction-relu-logits__WoxXbPL",
        ];
        let corpus = include_str!("../../testdata/final_texts.jsonl");
        let mut passing = 0;
        let mut unexpected = Vec::new();
        let mut hit = Vec::new();
        for line in corpus.lines().filter(|l| !l.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            passing += 1;
            let trial = row["trial"].as_str().unwrap();
            let text = row["text"].as_str().unwrap();
            let projection = with_messages(vec![message(Role::Assistant, vec![self::text(text)])]);
            assert!(
                !matches!(
                    narration(&projection, FinishReason::Stop),
                    Some(Narration::MalformedToolMarkup(_) | Narration::SpuriousSummary)
                ),
                "{trial}"
            );
            if announces_next_step(text) {
                let leaf = trial.rsplit('/').next().unwrap_or(trial);
                if REVIEWED.contains(&leaf) {
                    hit.push(leaf.to_string());
                } else {
                    unexpected.push(format!("{trial}: {text}"));
                }
            }
        }
        assert_eq!(passing, 135);
        assert!(unexpected.is_empty(), "{}", unexpected.join("\n---\n"));
        assert_eq!(hit.len(), REVIEWED.len());
    }

    fn apply_step(projection: &mut Projection, message: MessageId, step: u32) {
        projection.apply(&hya_native_v3_wire::domain::Envelope {
            seq: hya_native_v3_wire::domain::EventSeq(0),
            ts_millis: 0,
            event: hya_native_v3_wire::domain::Event::StepStarted {
                session: SessionId::new(),
                message,
                step,
                view: None,
            },
        });
    }
}
