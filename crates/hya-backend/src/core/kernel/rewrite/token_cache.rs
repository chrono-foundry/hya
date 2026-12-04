use std::collections::{HashMap, HashSet};
use std::ops::AddAssign;

use hya_native_v3_wire::domain::bench::phase::{self, TOKEN_ESTIMATE, Timer};
use hya_native_v3_wire::domain::context::{
    ReasoningReplayPolicy, ToolImageReplay, current_turn_start, tool_attachment_limit_notice,
    tool_result_text,
};
use hya_native_v3_wire::domain::context_tokens::{
    CalibratedTokenizer, TokenAccounting, TokenAccountingMode, Tokenizer,
};
use hya_native_v3_wire::domain::{Message, MessageId, Part, PartId, ToolPartState};
use hya_provider::CompletionRequest;
use hya_tool::rewrite::ModelWindow;

use crate::core::kernel::request::part_id;
use serde_json::Value;

// Matches the ABI estimator's charge for a replayed image.
const IMAGE_TOKENS: usize = 5_000;

#[derive(Clone, Copy, Default)]
struct Counts {
    without_images: usize,
    with_omission_notices: usize,
    signed: usize,
    provider_data: usize,
    reasoning_content: usize,
    google_thought: usize,
}

impl AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        self.without_images += other.without_images;
        self.with_omission_notices += other.with_omission_notices;
        self.signed += other.signed;
        self.provider_data += other.provider_data;
        self.reasoning_content += other.reasoning_content;
        self.google_thought += other.google_thought;
    }
}

// Each record covers the content and eviction revisions of this rendered
// message. The renderer drops a part's memo at either revision boundary.
#[derive(Default)]
pub(crate) struct MessageMemo {
    parts: HashMap<PartId, Counts>,
    subtotals: Vec<Counts>,
    image_ids: HashSet<PartId>,
    summary: MessageCounts,
}

impl MessageMemo {
    pub(crate) fn truncate(&mut self, from: usize) {
        self.subtotals.truncate(from);
    }

    pub(crate) fn forget_part(&mut self, id: PartId) {
        self.parts.remove(&id);
        self.image_ids.remove(&id);
    }

    pub(crate) fn replace_part(&mut self, index: usize, id: PartId) {
        self.forget_part(id);
        self.truncate(index);
    }

    pub(crate) fn update(&mut self, message: &Message) {
        self.count_message(message, matches!(message, Message::Assistant { .. }));
    }

    fn count_message(&mut self, message: &Message, memoize: bool) {
        let _timer = Timer::new(TOKEN_ESTIMATE);
        self.summary.turn_boundary = false;
        self.summary.counts = match message {
            Message::System { content, .. } => {
                let tokens = text_tokens(content);
                Counts {
                    without_images: tokens,
                    with_omission_notices: tokens,
                    ..Counts::default()
                }
            }
            Message::User { parts, .. } | Message::Assistant { parts, .. } => {
                self.summary.turn_boundary = matches!(message, Message::User { .. })
                    && current_turn_start(std::slice::from_ref(message)).is_some();
                let mut counts = self.subtotals.last().copied().unwrap_or_default();
                for part in &parts[self.subtotals.len()..] {
                    let id = part_id(part);
                    counts += match self.parts.get(&id) {
                        Some(&count) => count,
                        None => {
                            let count = count_part(part, &mut self.image_ids);
                            // User rows can contain file IDs supplied independently
                            // of the projected parts. They are rendered as a unit.
                            if memoize {
                                self.parts.insert(id, count);
                            }
                            count
                        }
                    };
                    self.subtotals.push(counts);
                }
                counts
            }
        };
    }
}

#[derive(Clone, Copy, Default)]
struct MessageCounts {
    counts: Counts,
    turn_boundary: bool,
}

#[derive(Clone, Copy, Default)]
struct Prefix {
    counts: Counts,
    turn_start: Option<usize>,
    reported: Option<(usize, usize)>,
    assistant: Option<usize>,
}

impl Prefix {
    fn append(&mut self, index: usize, message: &Message, summary: MessageCounts) {
        self.counts += summary.counts;
        if summary.turn_boundary {
            self.turn_start = Some(index);
            self.counts.signed = 0;
        }
        if let Message::Assistant {
            last_round, tokens, ..
        } = message
        {
            self.assistant = Some(index);
            if let Some(usage) = last_round
                .as_ref()
                .or(tokens.as_ref())
                .filter(|u| !u.is_zero())
            {
                self.reported =
                    Some((index, usize::try_from(usage.prompt()).unwrap_or(usize::MAX)));
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ImageAdjustment {
    omitted: usize,
    active: usize,
}

fn attachment_tokens(part: &Part, images: &ToolImageReplay<'_>) -> usize {
    if let Part::Tool {
        id,
        state: ToolPartState::Completed { output, .. },
        ..
    } = part
    {
        return images
            .attachments(id, output, |_, _| true)
            .map(|(_, _, notice)| notice.as_deref().map_or(IMAGE_TOKENS, text_tokens))
            .sum();
    }
    0
}

fn count_part(part: &Part, image_ids: &mut HashSet<PartId>) -> Counts {
    use ReasoningReplayPolicy::{GoogleThought, ReasoningContent, SignedCurrentTurn};
    if let Part::Reasoning {
        text,
        provider_data,
        ..
    } = part
    {
        let data = provider_data.as_ref().map_or(0, json_tokens);
        let full = text_tokens(text) + data;
        return Counts {
            signed: if SignedCurrentTurn.replays(Some(0), 1, part) {
                full
            } else {
                0
            },
            provider_data: data,
            reasoning_content: if ReasoningContent.replays(None, 0, part) {
                full
            } else {
                0
            },
            google_thought: if GoogleThought.replays(None, 0, part) {
                full
            } else {
                0
            },
            ..Counts::default()
        };
    }
    let base = estimate_part(part);
    let unsupported = attachment_tokens(part, &ToolImageReplay::new(&[], false));
    if unsupported != 0 {
        image_ids.insert(part_id(part));
    }
    Counts {
        without_images: base + unsupported,
        with_omission_notices: base + attachment_tokens(part, &ToolImageReplay::new(&[], true)),
        ..Counts::default()
    }
}

/// Rolling message subtotals. Only the newest assistant's last step can
/// replace an omission notice with an image or an over-budget notice.
#[derive(Default)]
pub(crate) struct RoundTokenCache {
    pub(crate) messages: HashMap<MessageId, MessageMemo>,
    prefixes: Vec<Prefix>,
    images: Option<ImageAdjustment>,
    image_owners: HashMap<PartId, Vec<usize>>,
    image_log: Vec<(usize, PartId)>,
}

impl RoundTokenCache {
    pub(crate) fn update(&mut self, messages: &[Message], from: usize) {
        let _timer = Timer::new(TOKEN_ESTIMATE);
        self.prefixes.truncate(from);
        while self
            .image_log
            .last()
            .is_some_and(|(index, _)| *index >= from)
        {
            let Some((_, id)) = self.image_log.pop() else {
                break;
            };
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.image_owners.entry(id)
            {
                entry.get_mut().pop();
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
        let mut prefix = self.prefixes.last().copied().unwrap_or_default();
        for (index, message) in messages.iter().enumerate().skip(from) {
            let memo = &self.messages[&message.id()];
            prefix.append(index, message, memo.summary);
            self.prefixes.push(prefix);
            for &id in &memo.image_ids {
                self.image_owners.entry(id).or_default().push(index);
                self.image_log.push((index, id));
            }
        }
        self.images = self.image_adjustment(messages, prefix.assistant, messages.len());
    }

    pub(crate) fn len(&self) -> usize {
        self.prefixes.len()
    }

    pub(crate) fn stable_prefix(&self) -> Option<usize> {
        self.prefixes.last().and_then(|prefix| prefix.assistant)
    }

    pub(crate) fn totals(&self) -> TranscriptTokens {
        let total = self.prefixes.last().copied().unwrap_or_default();
        let anchor = total
            .reported
            .map(|(index, reported)| (self.prefixes[index], reported));
        TranscriptTokens {
            total,
            anchor,
            images: if self.len() == 0 {
                Some(ImageAdjustment::default())
            } else {
                self.images
            },
        }
    }

    pub(crate) fn with_suffix(&self, messages: &[Message], cut: usize) -> TranscriptTokens {
        if cut == messages.len() && cut == self.len() {
            return self.totals();
        }
        let mut total = cut
            .checked_sub(1)
            .map_or_else(Prefix::default, |i| self.prefixes[i]);
        for (index, message) in messages.iter().enumerate().skip(cut) {
            let mut memo = MessageMemo::default();
            // Hook-supplied parts need not have unique IDs within their message.
            memo.count_message(message, false);
            total.append(index, message, memo.summary);
        }
        // Admission uses the local estimate. Provider usage is only compared
        // with the unpatched transcript during rewrite preflight.
        TranscriptTokens {
            total,
            anchor: None,
            images: self.image_adjustment(messages, total.assistant, cut),
        }
    }

    fn image_adjustment(
        &self,
        messages: &[Message],
        assistant: Option<usize>,
        shared: usize,
    ) -> Option<ImageAdjustment> {
        let mut result = ImageAdjustment::default();
        let Some(index) = assistant else {
            return Some(result);
        };
        let message = &messages[index];
        let Message::Assistant {
            parts,
            last_step_start: Some(start),
            ..
        } = message
        else {
            return Some(result);
        };
        let omitted = ToolImageReplay::new(&[], true);
        let images = ToolImageReplay::new(std::slice::from_ref(message), true);
        for part in parts.iter().skip(*start) {
            if matches!(
                part,
                Part::Tool {
                    state: ToolPartState::Completed { .. },
                    ..
                }
            ) && self
                .image_owners
                .get(&part_id(part))
                .is_some_and(|owners| owners.iter().any(|&owner| owner < shared && owner != index))
            {
                // Replay keys are PartIds. An imported transcript can reuse
                // an ID in another message, making that image round-dependent too.
                return None;
            }
            if index < shared {
                result.omitted += attachment_tokens(part, &omitted);
                result.active += attachment_tokens(part, &images);
            }
        }
        // The hook's suffix is already being counted. Include all its parts
        // here so replay also handles repeated IDs within that replacement.
        for message in &messages[shared..] {
            if let Message::Assistant { parts, .. } | Message::User { parts, .. } = message {
                for part in parts {
                    result.omitted += attachment_tokens(part, &omitted);
                    result.active += attachment_tokens(part, &images);
                }
            }
        }
        Some(result)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct TranscriptTokens {
    total: Prefix,
    anchor: Option<(Prefix, usize)>,
    images: Option<ImageAdjustment>,
}

impl TranscriptTokens {
    fn estimate(self, prefix: Prefix, window: ModelWindow) -> Option<usize> {
        let counts = prefix.counts;
        let base = if window.sends_tool_images {
            let tokens = counts.with_omission_notices;
            if prefix.assistant == self.total.assistant {
                let adjustment = self.images?;
                tokens - adjustment.omitted + adjustment.active
            } else {
                tokens
            }
        } else {
            counts.without_images
        };
        let reasoning = match window.reasoning_replay {
            ReasoningReplayPolicy::None => 0,
            ReasoningReplayPolicy::ProviderData => counts.provider_data,
            ReasoningReplayPolicy::ReasoningContent => counts.reasoning_content,
            ReasoningReplayPolicy::GoogleThought => counts.google_thought,
            ReasoningReplayPolicy::SignedCurrentTurn => {
                if prefix.turn_start.is_some() && prefix.turn_start == self.total.turn_start {
                    counts.signed
                } else {
                    0
                }
            }
        };
        Some(base + reasoning)
    }

    pub(crate) fn pressure(self, window: ModelWindow, mode: TokenAccountingMode) -> Option<usize> {
        let estimate = self.estimate(self.total, window)?;
        let Some((prefix, reported)) = self.anchor else {
            return Some(estimate);
        };
        let prefix = self.estimate(prefix, window)?;
        let anchored = reported.saturating_add(estimate - prefix);
        Some(match mode {
            TokenAccountingMode::Estimate => estimate,
            TokenAccountingMode::Provider => anchored,
            // Pressure in Auto mode has always used the local count as a floor.
            TokenAccountingMode::Auto
                if window.usage_reporting
                    && (prefix == 0
                        || (0.5..=2.0).contains(&(reported as f64 / prefix as f64))) =>
            {
                estimate.max(anchored)
            }
            TokenAccountingMode::Auto => estimate,
        })
    }
}

/// Local context estimate for all candidate attempts of one composed request.
/// Reported usage influences rewrite pressure only.
#[derive(Default)]
pub struct RequestTokenEstimate {
    totals: Option<TranscriptTokens>,
    overhead: Option<usize>,
    edited_windows: Vec<(ReasoningReplayPolicy, bool, usize)>,
}

impl RequestTokenEstimate {
    pub(crate) fn new(totals: Option<TranscriptTokens>, overhead: usize) -> Self {
        Self {
            totals,
            overhead: Some(overhead),
            ..Self::default()
        }
    }

    /// Estimate this request's input tokens for the candidate's replay settings.
    /// When history is replaced, use the reference estimator once per replay configuration.
    pub fn estimate(&mut self, request: &CompletionRequest, window: ModelWindow) -> usize {
        let _timer = Timer::new(TOKEN_ESTIMATE);
        if let Some(count) = self
            .totals
            .and_then(|totals| totals.estimate(totals.total, window))
        {
            return self.overhead.unwrap_or_default() + count;
        }
        let policy = window.reasoning_replay;
        let images = window.sends_tool_images;
        if let Some((_, _, count)) = self
            .edited_windows
            .iter()
            .find(|(r, i, _)| *r == policy && *i == images)
        {
            return *count;
        }
        phase::count(phase::REQUEST_TOKEN_FULL_SCANS, 1);
        let accounting = TokenAccounting::default().with_tool_images(images);
        let count = match self.overhead {
            Some(overhead) => {
                overhead + accounting.estimate_with_reasoning_policy(&request.messages, policy)
            }
            None => accounting.estimate_request(
                &request.messages,
                request.system.as_deref(),
                &request.tools,
                policy,
            ),
        };
        self.edited_windows.push((policy, images, count));
        count
    }
}

pub(super) fn uncached_tokens(
    accounting: &TokenAccounting,
    messages: &[Message],
    window: ModelWindow,
    stale: bool,
) -> usize {
    let _timer = hya_native_v3_wire::domain::bench::phase::Timer::new(
        hya_native_v3_wire::domain::bench::phase::TOKEN_ESTIMATE,
    );
    if stale {
        return accounting.estimate_with_reasoning_policy(messages, window.reasoning_replay);
    }
    let measured = accounting
        .tokens_in_use_with_reasoning_policy(
            messages,
            window.usage_reporting,
            window.reasoning_replay,
        )
        .tokens;
    if accounting.mode() == TokenAccountingMode::Auto {
        measured.max(accounting.estimate_with_reasoning_policy(messages, window.reasoning_replay))
    } else {
        measured
    }
}

fn estimate_part(part: &Part) -> usize {
    match part {
        Part::Text { text, .. } => text_tokens(text),
        Part::Reasoning { .. } => unreachable!("reasoning uses its replay-specific counts"),
        Part::Media {
            media_type, data, ..
        } => {
            if media_type
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
            {
                IMAGE_TOKENS
            } else {
                data.len() / 4
            }
        }
        Part::Tool { name, state, .. } => {
            text_tokens(name.as_str())
                + match state {
                    ToolPartState::Pending { input } | ToolPartState::Running { input } => {
                        json_tokens(input)
                    }
                    ToolPartState::Completed { input, output, .. } => {
                        json_tokens(input)
                            + text_tokens(&tool_result_text(output))
                            + tool_attachment_limit_notice(output).map_or(0, text_tokens)
                    }
                    ToolPartState::Error {
                        input,
                        message,
                        value,
                    } => {
                        json_tokens(input)
                            + text_tokens(message)
                            + value.as_ref().map_or(0, json_tokens)
                    }
                }
        }
    }
}

fn json_tokens(value: &Value) -> usize {
    match value.as_str() {
        Some(text) => text_tokens(text),
        None => text_tokens(&value.to_string()),
    }
}

const PUNCT: u8 = 0;
const LOWER: u8 = 1;
const UPPER: u8 = 2;
const DIGIT: u8 = 3;
const BLANK: u8 = 4;
const NEWLINE: u8 = 5;

const ASCII_CLASS: [u8; 256] = {
    let mut classes = [PUNCT; 256];
    let mut i = 0;
    while i < classes.len() {
        classes[i] = match i as u8 {
            b'a'..=b'z' => LOWER,
            b'A'..=b'Z' => UPPER,
            b'0'..=b'9' => DIGIT,
            b' ' | b'\t' => BLANK,
            b'\n' => NEWLINE,
            _ => PUNCT,
        };
        i += 1;
    }
    classes
};

// The ABI-locked estimator is the source of the calibration. Use its Unicode
// path and check the host ASCII fast path against it in tests.
fn text_tokens(text: &str) -> usize {
    if !text.is_ascii() {
        return CalibratedTokenizer.count_text(text);
    }
    let mut units = 0u64;
    let mut bytes = text
        .bytes()
        .map(|byte| ASCII_CLASS[usize::from(byte)])
        .peekable();
    while let Some(class) = bytes.next() {
        match class {
            LOWER | UPPER | DIGIT => {
                let mut run = 1u64;
                let mut digits = u64::from(class == DIGIT);
                let mut changes = 0u64;
                let mut previous = class;
                while let Some(next) =
                    bytes.next_if(|class| matches!(*class, LOWER | UPPER | DIGIT))
                {
                    digits += u64::from(next == DIGIT);
                    changes += u64::from(run >= 2 && previous + next == LOWER + UPPER);
                    previous = next;
                    run += 1;
                }
                units += if digits == run {
                    11 + 6 * run
                } else {
                    15 + run.min(12).saturating_sub(4)
                        + 8 * run.saturating_sub(12)
                        + 7 * digits
                        + 5 * changes
                };
            }
            NEWLINE => {
                while bytes
                    .next_if(|class| matches!(*class, BLANK | NEWLINE))
                    .is_some()
                {}
                units += 9;
            }
            BLANK => {
                if bytes.next_if_eq(&BLANK).is_some() {
                    while bytes.next_if_eq(&BLANK).is_some() {}
                    units += 15;
                }
            }
            PUNCT => {
                while bytes.next_if_eq(&PUNCT).is_some() {}
                units += 15;
            }
            _ => unreachable!(),
        }
    }
    usize::try_from((units + 8) / 16).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_classes_match_the_abi_estimator() -> Result<(), std::str::Utf8Error> {
        for first in 0..128 {
            for second in 0..128 {
                for third in 0..128 {
                    let bytes = [first, second, third];
                    let text = std::str::from_utf8(&bytes)?;
                    assert_eq!(
                        text_tokens(text),
                        CalibratedTokenizer.count_text(text),
                        "{text:?}"
                    );
                }
            }
        }
        for text in [
            "",
            "µaB3漢字🍺\r\n    abc",
            "0",
            "01234567890",
            "0AbCdEéF",
            "\t \t",
            "AbA8Zz04aBcDeFeEa1f",
            "x123bc",
            "01234abcd",
            "\n \n\tword",
            "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=",
            ".................",
        ] {
            for repeats in 1..32 {
                let text = text.repeat(repeats);
                assert_eq!(
                    text_tokens(&text),
                    CalibratedTokenizer.count_text(&text),
                    "{text:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn last_message_tool_patch_reuses_prefix_except_for_image_aliases_on_vision_routes() {
        use hya_native_v3_wire::domain::{ModelRef, ToolCallId};
        use serde_json::json;

        fn assistant(id: MessageId, parts: Vec<Part>) -> Message {
            Message::Assistant {
                id,
                parts,
                agent: "build".into(),
                model: "provider/model".into(),
                finish: None,
                tokens: None,
                last_round: None,
                last_step_start: Some(0),
            }
        }

        fn tool(id: PartId, output: Value) -> Part {
            Part::Tool {
                id,
                call_id: ToolCallId::new(),
                name: "read".into(),
                state: ToolPartState::Completed {
                    input: json!({"path":"src/lib.rs"}),
                    output,
                    time_ms: 1,
                },
                provider_data: None,
            }
        }

        let image_id = PartId::new();
        let latest = MessageId::new();
        let ordinary_id = PartId::new();
        let history = vec![
            assistant(
                MessageId::new(),
                vec![tool(
                    image_id,
                    json!({
                        "output": "previous image",
                        "attachments": [{"mime":"image/png","url":"data:image/png;base64,AAA"}]
                    }),
                )],
            ),
            assistant(latest, vec![tool(ordinary_id, json!("original"))]),
        ];
        let mut cache = RoundTokenCache::default();
        for message in &history {
            cache
                .messages
                .entry(message.id())
                .or_default()
                .update(message);
        }
        cache.update(&history, 0);

        for (tool_id, aliases_image) in [(ordinary_id, false), (image_id, true)] {
            let mut messages = history.clone();
            messages[1] = assistant(latest, vec![tool(tool_id, json!("edited"))]);
            let request = crate::core::kernel::request::request_with_messages(
                "",
                vec![],
                &ModelRef::new("provider/model"),
                messages,
                None,
            );
            let mut estimate =
                RequestTokenEstimate::new(Some(cache.with_suffix(&request.messages, 1)), 0);
            let policy = ReasoningReplayPolicy::None;
            for sends_tool_images in [false, true] {
                let window = ModelWindow {
                    max_context: 100_000,
                    reasoning_replay: policy,
                    sends_tool_images,
                    usage_reporting: false,
                };
                let expected = TokenAccounting::default()
                    .with_tool_images(sends_tool_images)
                    .estimate_request(
                        &request.messages,
                        request.system.as_deref(),
                        &request.tools,
                        policy,
                    );
                assert_eq!(estimate.estimate(&request, window), expected);
                assert_eq!(
                    estimate.edited_windows.len(),
                    usize::from(aliases_image && sends_tool_images)
                );
            }
        }
    }
}
