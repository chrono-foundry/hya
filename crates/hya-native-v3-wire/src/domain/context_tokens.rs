//! Token accounting: local token estimation and reported-usage reconciliation.

use std::sync::Arc;

use serde_json::Value;

use crate::domain::context::{
    ReasoningReplayPolicy, ToolImageReplay, current_turn_start, tool_attachment_limit_notice,
    tool_result_text,
};
pub use crate::domain::tokens::{TokenAccountingMode, TokenSource};
use crate::domain::{Message, Part, PartId, ToolPartState, ToolSchema};

/// Counts tokens for a text fragment.
pub trait Tokenizer: Send + Sync {
    /// Stable tokenizer name.
    fn name(&self) -> &str;
    /// Estimated token count for `text`.
    fn count_text(&self, text: &str) -> usize;
}

const IMAGE_TOKENS: usize = 5_000;
const PLAUSIBLE_MIN_RATIO: f64 = 0.5;
const PLAUSIBLE_MAX_RATIO: f64 = 2.0;

/// Structure-aware token estimator calibrated against `o200k_base`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CalibratedTokenizer;

impl Tokenizer for CalibratedTokenizer {
    fn name(&self) -> &str {
        "calibrated"
    }

    fn count_text(&self, text: &str) -> usize {
        let (bytes, mut i, mut sixteenths) = (text.as_bytes(), 0usize, 0u64);
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_alphanumeric() {
                let (start, mut digits, mut changes) = (i, 0u64, 0u64);
                while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                    digits += u64::from(bytes[i].is_ascii_digit());
                    if i - start >= 2
                        && bytes[i].is_ascii_alphabetic()
                        && bytes[i - 1].is_ascii_alphabetic()
                    {
                        changes += u64::from(
                            bytes[i].is_ascii_uppercase() != bytes[i - 1].is_ascii_uppercase(),
                        );
                    }
                    i += 1;
                }
                let run = (i - start) as u64;
                sixteenths += if digits == run {
                    11 + 6 * run
                } else {
                    15 + run.min(12).saturating_sub(4)
                        + 8 * run.saturating_sub(12)
                        + 7 * digits
                        + 5 * changes
                };
            } else if b == b'\n' {
                i += 1;
                while i < bytes.len() && matches!(bytes[i], b'\n' | b'\t' | b' ') {
                    i += 1;
                }
                sixteenths += 9;
            } else if b == b' ' || b == b'\t' {
                let start = i;
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
                if i - start > 1 {
                    sixteenths += 15;
                }
            } else if b.is_ascii() {
                while i < bytes.len()
                    && bytes[i].is_ascii()
                    && !bytes[i].is_ascii_alphanumeric()
                    && !matches!(bytes[i], b'\n' | b'\t' | b' ')
                {
                    i += 1;
                }
                sixteenths += 15;
            } else {
                let Some(ch) = text.get(i..).unwrap_or_default().chars().next() else {
                    break;
                };
                sixteenths += if ch as u32 >= 0x2E80 { 13 } else { 17 };
                i += ch.len_utf8();
            }
        }
        usize::try_from((sixteenths + 8) / 16).unwrap_or(usize::MAX)
    }
}

pub_struct! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    TokenCount { tokens: usize, source: TokenSource };
}

/// Decides which token count to believe for a route, and estimates the rest.
#[derive(Clone)]
pub struct TokenAccounting {
    mode: TokenAccountingMode,
    tokenizer: Arc<dyn Tokenizer>,
    sends_tool_images: bool,
}

impl Default for TokenAccounting {
    fn default() -> Self {
        Self::new(TokenAccountingMode::default())
    }
}

impl std::fmt::Debug for TokenAccounting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenAccounting")
            .field("mode", &self.mode)
            .field("tokenizer", &self.tokenizer.name())
            .finish()
    }
}

impl TokenAccounting {
    /// Accounting in `mode` backed by [`CalibratedTokenizer`].
    #[must_use]
    pub fn new(mode: TokenAccountingMode) -> Self {
        Self {
            mode,
            tokenizer: Arc::new(CalibratedTokenizer),
            sends_tool_images: true,
        }
    }
    /// Estimate tool results using the route's image-attachment capability.
    #[must_use]
    pub fn with_tool_images(&self, sends_tool_images: bool) -> Self {
        Self {
            sends_tool_images,
            ..self.clone()
        }
    }
    /// Configured mode.
    #[must_use]
    pub const fn mode(&self) -> TokenAccountingMode {
        self.mode
    }
    /// Backing tokenizer.
    #[must_use]
    pub fn tokenizer(&self) -> &dyn Tokenizer {
        self.tokenizer.as_ref()
    }
    /// Estimated tokens for `messages` with route reasoning replay `policy`.
    #[must_use]
    pub fn estimate_with_reasoning_policy(
        &self,
        messages: &[Message],
        policy: ReasoningReplayPolicy,
    ) -> usize {
        self.estimate_range(messages, 0..messages.len(), Some(policy))
    }
    /// Estimated tokens for `messages`, counting every reasoning part.
    #[must_use]
    pub fn estimate(&self, messages: &[Message]) -> usize {
        self.estimate_range(messages, 0..messages.len(), None)
    }
    /// Estimate a composed request from messages, system instructions, and tool schemas.
    #[must_use]
    pub fn estimate_request(
        &self,
        messages: &[Message],
        system: Option<&str>,
        tools: &[ToolSchema],
        policy: ReasoningReplayPolicy,
    ) -> usize {
        self.estimate_with_reasoning_policy(messages, policy)
            + system.map_or(0, |s| self.tokenizer.count_text(s))
            + tools
                .iter()
                .map(|t| {
                    self.tokenizer.count_text(t.name.as_str())
                        + self.tokenizer.count_text(&t.description)
                        + self.estimate_json(&t.input_schema)
                })
                .sum::<usize>()
    }
    /// Best available window occupancy for `messages`.
    #[must_use]
    pub fn tokens_in_use(&self, messages: &[Message], usage_reporting: bool) -> TokenCount {
        self.count_in_use(messages, usage_reporting, None)
    }
    /// [`Self::tokens_in_use`] for a known route reasoning replay policy.
    #[must_use]
    pub fn tokens_in_use_with_reasoning_policy(
        &self,
        messages: &[Message],
        usage_reporting: bool,
        policy: ReasoningReplayPolicy,
    ) -> TokenCount {
        self.count_in_use(messages, usage_reporting, Some(policy))
    }

    fn estimate_range(
        &self,
        messages: &[Message],
        range: std::ops::Range<usize>,
        policy: Option<ReasoningReplayPolicy>,
    ) -> usize {
        let turn_start = current_turn_start(messages);
        let images = ToolImageReplay::new(messages, self.sends_tool_images);
        messages
            .get(range.clone())
            .unwrap_or_default()
            .iter()
            .zip(range)
            .map(|(msg, idx)| match msg {
                Message::User { parts, .. } | Message::Assistant { parts, .. } => parts
                    .iter()
                    .map(|part| match (part, policy) {
                        (Part::Reasoning { .. }, Some(pol))
                            if !pol.replays(turn_start, idx, part) =>
                        {
                            0
                        }
                        (
                            Part::Reasoning { provider_data, .. },
                            Some(ReasoningReplayPolicy::ProviderData),
                        ) => provider_data.as_ref().map_or(0, |v| self.estimate_json(v)),
                        _ => self.estimate_part(part, &images),
                    })
                    .sum(),
                Message::System { content, .. } => self.tokenizer.count_text(content),
            })
            .sum()
    }

    fn count_in_use(
        &self,
        messages: &[Message],
        usage_reporting: bool,
        policy: Option<ReasoningReplayPolicy>,
    ) -> TokenCount {
        let estimated = TokenCount {
            tokens: self.estimate_range(messages, 0..messages.len(), policy),
            source: TokenSource::Estimate,
        };
        if self.mode == TokenAccountingMode::Estimate {
            return estimated;
        }
        let Some((index, reported)) = messages.iter().enumerate().rev().find_map(|(i, m)| {
            let Message::Assistant {
                last_round, tokens, ..
            } = m
            else {
                return None;
            };
            let u = last_round.as_ref().or(tokens.as_ref())?;
            (!u.is_zero()).then(|| (i, usize::try_from(u.prompt()).unwrap_or(usize::MAX)))
        }) else {
            return estimated;
        };
        let anchored = TokenCount {
            tokens: reported.saturating_add(self.estimate_range(
                messages,
                index + 1..messages.len(),
                policy,
            )),
            source: TokenSource::Provider,
        };
        if self.mode == TokenAccountingMode::Provider {
            return anchored;
        }
        if !usage_reporting {
            return estimated;
        }
        let prefix = self.estimate_range(messages, 0..index + 1, policy);
        if prefix == 0
            || (PLAUSIBLE_MIN_RATIO..=PLAUSIBLE_MAX_RATIO)
                .contains(&(reported as f64 / prefix as f64))
        {
            anchored
        } else {
            estimated
        }
    }

    fn estimate_part(&self, part: &Part, images: &ToolImageReplay<'_>) -> usize {
        match part {
            Part::Reasoning {
                text,
                provider_data,
                ..
            } => {
                self.tokenizer.count_text(text)
                    + provider_data.as_ref().map_or(0, |v| self.estimate_json(v))
            }
            Part::Text { text, .. } => self.tokenizer.count_text(text),
            Part::Media { media_type, .. }
                if media_type
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("image/")) =>
            {
                IMAGE_TOKENS
            }
            Part::Media { data, .. } => data.len() / 4,
            Part::Tool {
                id, name, state, ..
            } => {
                self.tokenizer.count_text(name.as_str())
                    + match state {
                        ToolPartState::Pending { input } | ToolPartState::Running { input } => {
                            self.estimate_json(input)
                        }
                        ToolPartState::Completed { input, output, .. } => {
                            self.estimate_json(input)
                                + self.estimate_tool_output(id, output, images)
                        }
                        ToolPartState::Error {
                            input,
                            message,
                            value,
                            ..
                        } => {
                            self.estimate_json(input)
                                + self.tokenizer.count_text(message)
                                + value.as_ref().map_or(0, |v| self.estimate_json(v))
                        }
                    }
            }
        }
    }

    fn estimate_tool_output(
        &self,
        id: &PartId,
        output: &Value,
        images: &ToolImageReplay<'_>,
    ) -> usize {
        let attachments: usize = images
            .attachments(id, output, |_, _| true)
            .map(|(_, _, n)| n.map_or(IMAGE_TOKENS, |s| self.tokenizer.count_text(&s)))
            .sum();
        let limit =
            tool_attachment_limit_notice(output).map_or(0, |t| self.tokenizer.count_text(t));
        self.tokenizer.count_text(&tool_result_text(output)) + attachments + limit
    }

    fn estimate_json(&self, value: &Value) -> usize {
        match value.as_str() {
            Some(text) => self.tokenizer.count_text(text),
            None => self.tokenizer.count_text(&value.to_string()),
        }
    }
}
