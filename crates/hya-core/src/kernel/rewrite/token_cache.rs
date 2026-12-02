use std::collections::HashMap;

use hya_proto::context::{
    ReasoningReplayPolicy, ToolImageReplay, current_turn_start, tool_attachment_limit_notice,
    tool_result_text,
};
use hya_proto::context_tokens::{
    CalibratedTokenizer, TokenAccounting, TokenAccountingMode, Tokenizer,
};
use hya_proto::{Message, Part, PartId, ToolPartState};
use hya_tool::rewrite::ModelWindow;
use serde_json::Value;

/// Reuses unchanged part estimates across rounds of a single turn.
#[derive(Default)]
pub struct RoundTokenCache {
    parts: HashMap<PartId, CountedPart>,
}

// Matches the ABI estimator's charge for a replayed image.
const IMAGE_TOKENS: usize = 5_000;

struct CountedPart {
    part: Part,
    tokens: usize,
    provider_data_only: bool,
}

impl RoundTokenCache {
    pub(super) fn clear(&mut self) {
        self.parts.clear();
    }

    pub(super) fn tokens(
        &mut self,
        messages: &[Message],
        window: ModelWindow,
        mode: TokenAccountingMode,
        stale: bool,
    ) -> usize {
        let images = ToolImageReplay::new(messages, window.sends_tool_images);
        let reported = (!stale && mode != TokenAccountingMode::Estimate)
            .then(|| {
                messages
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(index, message)| {
                        let Message::Assistant {
                            last_round, tokens, ..
                        } = message
                        else {
                            return None;
                        };
                        let usage = last_round.as_ref().or(tokens.as_ref())?;
                        (!usage.is_zero())
                            .then(|| (index, usize::try_from(usage.prompt()).unwrap_or(usize::MAX)))
                    })
            })
            .flatten();
        let turn_start = current_turn_start(messages);
        let mut estimate = 0;
        let mut prefix = 0;
        for (index, message) in messages.iter().enumerate() {
            estimate += match message {
                Message::User { parts, .. } | Message::Assistant { parts, .. } => parts
                    .iter()
                    .map(|part| {
                        if matches!(part, Part::Reasoning { .. })
                            && !window.reasoning_replay.replays(turn_start, index, part)
                        {
                            return 0;
                        }
                        let tokens = self.part_tokens(
                            part,
                            window.reasoning_replay == ReasoningReplayPolicy::ProviderData,
                        );
                        if let Part::Tool {
                            id,
                            state: ToolPartState::Completed { output, .. },
                            ..
                        } = part
                        {
                            // Replay is round-dependent even when the result is unchanged.
                            tokens
                                + images
                                    .attachments(id, output, |_, _| true)
                                    .map(|(_, _, notice)| {
                                        notice.as_deref().map_or(IMAGE_TOKENS, text_tokens)
                                    })
                                    .sum::<usize>()
                        } else {
                            tokens
                        }
                    })
                    .sum::<usize>(),
                Message::System { content, .. } => text_tokens(content),
            };
            if reported.is_some_and(|(anchor, _)| anchor == index) {
                prefix = estimate;
            }
        }
        let Some((_, reported)) = reported else {
            return estimate;
        };
        let anchored = reported.saturating_add(estimate - prefix);
        match mode {
            TokenAccountingMode::Estimate => estimate,
            TokenAccountingMode::Provider => anchored,
            TokenAccountingMode::Auto => {
                // Same plausibility window as TokenAccounting. Pressure
                // always uses at least the local estimate in Auto mode.
                if window.usage_reporting
                    && (prefix == 0 || (0.5..=2.0).contains(&(reported as f64 / prefix as f64)))
                {
                    estimate.max(anchored)
                } else {
                    estimate
                }
            }
        }
    }

    fn part_tokens(&mut self, part: &Part, provider_data_only: bool) -> usize {
        let (id, provider_data_only) = match part {
            Part::Text { id, .. } => (*id, false),
            Part::Reasoning { id, .. } => (*id, provider_data_only),
            // Attachment-bearing results can contain megabytes of image data.
            Part::Tool {
                id,
                state: ToolPartState::Completed { output, .. },
                ..
            } if output.get("attachments").is_none() => (*id, false),
            _ => return estimate_part(part, false),
        };
        if let Some(cached) = self.parts.get(&id)
            && cached.provider_data_only == provider_data_only
            && same_part(&cached.part, part)
        {
            return cached.tokens;
        }
        let tokens = estimate_part(part, provider_data_only);
        self.parts.insert(
            id,
            CountedPart {
                part: part.clone(),
                tokens,
                provider_data_only,
            },
        );
        tokens
    }
}

pub(super) fn uncached_tokens(
    accounting: &TokenAccounting,
    messages: &[Message],
    window: ModelWindow,
    stale: bool,
) -> usize {
    let _timer = hya_proto::bench::phase::Timer::new(hya_proto::bench::phase::TOKEN_ESTIMATE);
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

// serde_json equality treats object order and the sign of zero as irrelevant.
// Neither is discarded when estimating the JSON as serialized.
fn same_part(a: &Part, b: &Part) -> bool {
    match (a, b) {
        (
            Part::Tool {
                name: a_name,
                state:
                    ToolPartState::Completed {
                        input: a_in,
                        output: a_out,
                        ..
                    },
                ..
            },
            Part::Tool {
                name: b_name,
                state:
                    ToolPartState::Completed {
                        input: b_in,
                        output: b_out,
                        ..
                    },
                ..
            },
        ) => a_name == b_name && same_json(a_in, b_in) && same_json(a_out, b_out),
        (
            Part::Reasoning {
                text: a_text,
                provider_data: a_data,
                ..
            },
            Part::Reasoning {
                text: b_text,
                provider_data: b_data,
                ..
            },
        ) => {
            a_text == b_text
                && match (a_data, b_data) {
                    (Some(a), Some(b)) => same_json(a, b),
                    (None, None) => true,
                    _ => false,
                }
        }
        // Pending, running and failed tools are cheap and can change in place.
        (Part::Tool { .. }, _) => false,
        _ => a == b,
    }
}

fn same_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((k1, v1), (k2, v2))| k1 == k2 && same_json(v1, v2))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_json(a, b))
        }
        (Value::Number(a), Value::Number(b)) if a.is_f64() && b.is_f64() => {
            a.as_f64().map(f64::to_bits) == b.as_f64().map(f64::to_bits)
        }
        _ => a == b,
    }
}

// Estimate the isolated part. Context-dependent replay is applied in tokens().
fn estimate_part(part: &Part, provider_data_only: bool) -> usize {
    match part {
        Part::Text { text, .. } => text_tokens(text),
        Part::Reasoning {
            text,
            provider_data,
            ..
        } => {
            let text = if provider_data_only {
                0
            } else {
                text_tokens(text)
            };
            text + provider_data.as_ref().map_or(0, json_tokens)
        }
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
    use hya_proto::{MessageId, TokenUsage, ToolCallId};
    use serde_json::json;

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
    fn round_cache_tracks_pressure_after_rewrites_and_route_changes() {
        let text_id = PartId::new();
        let tool_id = PartId::new();
        let call_id = ToolCallId::new();
        let user_id = MessageId::new();
        let assistant_id = MessageId::new();
        let reasoning_id = PartId::new();
        let media_id = PartId::new();
        let mut cache = RoundTokenCache::default();
        for (text, output) in [
            ("aaaaaaaaa", json!({"output":"one LONG TOOL answer"})),
            ("a  a  a  ", json!({"output":"----"})),
            ("a  a  a  ", json!({"output":"----"})),
            (
                "a  a  a  ",
                json!({"output":"----","attachments":[{"mime":"image/png","url":"data:image/png;base64,A"}]}),
            ),
            (
                "aaaaa漢",
                json!({"output":"evicted", "metadata":{"attachmentsTruncated":true}}),
            ),
        ] {
            let messages = [
                Message::User {
                    id: user_id,
                    parts: vec![
                        Part::Text {
                            id: text_id,
                            text: text.into(),
                        },
                        Part::Media {
                            id: media_id,
                            media_type: "image/png".into(),
                            data: "...".into(),
                            filename: None,
                        },
                    ],
                },
                Message::Assistant {
                    id: assistant_id,
                    agent: "agent".into(),
                    model: "provider/model".into(),
                    parts: vec![
                        Part::Reasoning {
                            id: reasoning_id,
                            text: "hidden thoughts".into(),
                            provider_data: Some(json!({"type": "reasoning_content", "x": "y"})),
                        },
                        Part::Tool {
                            id: tool_id,
                            call_id,
                            name: "test".into(),
                            state: ToolPartState::Completed {
                                input: json!({"empty":0}),
                                output,
                                time_ms: 0,
                            },
                            provider_data: None,
                        },
                    ],
                    last_step_start: Some(0),
                    last_round: Some(TokenUsage {
                        input: 6000,
                        ..TokenUsage::default()
                    }),
                    tokens: None,
                    finish: None,
                },
                Message::System {
                    id: MessageId::new(),
                    content: "a notice".into(),
                },
            ];
            for mode in [
                TokenAccountingMode::Estimate,
                TokenAccountingMode::Provider,
                TokenAccountingMode::Auto,
            ] {
                for reasoning_replay in [
                    ReasoningReplayPolicy::None,
                    ReasoningReplayPolicy::ReasoningContent,
                    ReasoningReplayPolicy::ProviderData,
                ] {
                    for flag in [false, true] {
                        let window = ModelWindow {
                            max_context: 100_000,
                            usage_reporting: flag,
                            reasoning_replay,
                            sends_tool_images: flag,
                        };
                        let accounting = TokenAccounting::new(mode).with_tool_images(flag);
                        for stale in [false, true] {
                            assert_eq!(
                                cache.tokens(&messages, window, mode, stale),
                                uncached_tokens(&accounting, &messages, window, stale)
                            );
                        }
                    }
                }
            }
        }
    }
}
