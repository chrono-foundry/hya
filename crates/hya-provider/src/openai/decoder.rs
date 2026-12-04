use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::value::{BorrowedStrDeserializer, StrDeserializer};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use hya_native_v3_wire::domain::{
    Event, FinishReason, MessageId, PartId, Role, SessionId, TokenUsage, ToolName,
};
use serde_json::{Value, json};

use crate::{Decoder, ProviderError};

use hya_native_v3_wire::domain::context::REASONING_CONTENT_TYPE;

use crate::wire::{BatchCoalescer, ChunkDecoder, DeltaKind, ToolAsm};

/// Stateful decoder for OpenAI Chat Completions SSE chunks.
///
/// The engine persists a text or reasoning part at its end event, so an open
/// part is closed before the next kind starts; otherwise the stored message
/// would list a later tool call before an earlier preamble.
pub struct OpenAiChatDecoder {
    session: SessionId,
    message: MessageId,
    reasoning_part: Option<PartId>,
    text_part: Option<PartId>,
    tools: BTreeMap<usize, ToolAsm>,
    finish: FinishReason,
    usage: TokenUsage,
    finished: bool,
}

impl OpenAiChatDecoder {
    /// Bind a new decoder to the turn's session and assistant message ids.
    #[must_use]
    pub fn new(session: SessionId, message: MessageId) -> Self {
        Self {
            session,
            message,
            reasoning_part: None,
            text_part: None,
            tools: BTreeMap::new(),
            finish: FinishReason::Stop,
            usage: TokenUsage::default(),
            finished: false,
        }
    }

    fn end_reasoning(&mut self, out: &mut BatchCoalescer<'_>) {
        if let Some(part) = self.reasoning_part.take() {
            out.events.push(Event::ReasoningEnd {
                session: self.session,
                message: self.message,
                part,
                provider_data: Some(json!({ "type": REASONING_CONTENT_TYPE })),
            });
        }
    }

    fn end_text(&mut self, out: &mut BatchCoalescer<'_>) {
        if let Some(part) = self.text_part.take() {
            out.events.push(Event::TextEnd {
                session: self.session,
                message: self.message,
                part,
            });
        }
    }

    fn close(&mut self, out: &mut BatchCoalescer<'_>) -> Result<(), ProviderError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let (session, message) = (self.session, self.message);
        let before = out.events.len();
        self.end_reasoning(out);
        self.end_text(out);
        for (_, entry) in std::mem::take(&mut self.tools) {
            let input = match entry.input() {
                Ok(input) => input,
                Err(error) => {
                    out.events.truncate(before);
                    return Err(error);
                }
            };
            out.events.push(Event::ToolCallRequested {
                session,
                message,
                part: entry.part,
                call: entry.call,
                name: ToolName::new(entry.name),
                input,
                provider_data: entry.provider_data,
            });
        }
        out.events.push(Event::MessageFinished {
            session,
            message,
            role: Role::Assistant,
            finish: self.finish,
            tokens: (!self.usage.is_zero()).then_some(self.usage),
            cause: None,
        });
        Ok(())
    }
}

impl Decoder for OpenAiChatDecoder {
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        let mut events = Vec::new();
        self.push_chunk(
            data,
            &mut BatchCoalescer {
                events: &mut events,
                merge: false,
            },
        )?;
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        let mut events = Vec::new();
        self.finish_chunk(&mut BatchCoalescer {
            events: &mut events,
            merge: false,
        })?;
        Ok(events)
    }
}

impl ChunkDecoder for OpenAiChatDecoder {
    fn push_chunk(
        &mut self,
        data: &str,
        out: &mut BatchCoalescer<'_>,
    ) -> Result<(), ProviderError> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            return self.close(out);
        }
        let legacy;
        let Parsed(frame) = match serde_json::from_str::<Parsed<Frame<'_>>>(data) {
            Ok(frame) => frame,
            Err(_) => {
                // Preserve Value's raw-wrapper semantics and original JSON errors.
                legacy = serde_json::from_str::<Value>(data)?;
                Parsed::deserialize(&legacy)?
            }
        };
        if let Some(usage) = frame.usage.0 {
            self.usage.merge(usage.normalize());
        }
        let Some(Choice {
            delta,
            finish_reason,
        }) = frame.choices.0
        else {
            return Ok(());
        };
        let Delta {
            reasoning_content,
            reasoning,
            content,
            tool_calls,
        } = delta;
        let (session, message) = (self.session, self.message);

        if let Some(Text(reasoning)) = reasoning_content.0.unwrap_or(reasoning).0
            && !reasoning.is_empty()
        {
            self.end_text(out);
            let part = match self.reasoning_part {
                Some(p) => p,
                None => {
                    let p = PartId::new();
                    self.reasoning_part = Some(p);
                    out.events.push(Event::ReasoningStart {
                        session,
                        message,
                        part: p,
                        reason: None,
                    });
                    p
                }
            };
            out.delta(DeltaKind::Reasoning, session, message, part, &reasoning);
        }

        if let Some(Text(content)) = content.0
            && !content.is_empty()
        {
            self.end_reasoning(out);
            let part = match self.text_part {
                Some(p) => p,
                None => {
                    let p = PartId::new();
                    self.text_part = Some(p);
                    out.events.push(Event::TextStart {
                        session,
                        message,
                        part: p,
                    });
                    p
                }
            };
            out.delta(DeltaKind::Text, session, message, part, &content);
        }

        for tool in tool_calls.0 {
            let index = tool
                .index
                .0
                .and_then(|i| usize::try_from(i).ok())
                .unwrap_or(0);
            let entry = self.tools.entry(index).or_insert_with(ToolAsm::new);
            if let Some(Text(id)) = tool.id.0.filter(|id| !id.0.is_empty()) {
                entry.set_provider_field("call_id", Value::String(id.into_owned()));
            }
            if let Some(Text(sig)) = tool
                .extra_content
                .google
                .thought_signature
                .0
                .filter(|sig| !sig.0.is_empty())
            {
                entry.set_provider_field(
                    "google_thought_signature",
                    Value::String(sig.into_owned()),
                );
            }
            let Function { name, arguments } = tool.function;
            let mut start = None;
            if let Some(Text(name)) = name.0
                && !entry.started
            {
                entry.started = true;
                entry.name = name.into_owned();
                start = Some(Event::ToolInputStart {
                    session,
                    message,
                    part: entry.part,
                    call: entry.call,
                    name: ToolName::new(&entry.name),
                });
            }
            if let Some(start) = start {
                self.end_reasoning(out);
                self.end_text(out);
                out.events.push(start);
            }
            if let Some(Text(args)) = arguments.0
                && !args.is_empty()
            {
                self.tools
                    .entry(index)
                    .or_insert_with(ToolAsm::new)
                    .delta_into(session, message, &args, out);
            }
        }

        if let Some(Text(finish)) = finish_reason.0 {
            self.finish = match finish.as_ref() {
                "tool_calls" => FinishReason::ToolCalls,
                "length" => FinishReason::Length,
                "content_filter" => FinishReason::Error,
                _ => FinishReason::Stop,
            };
        }
        Ok(())
    }

    fn finish_chunk(&mut self, out: &mut BatchCoalescer<'_>) -> Result<(), ProviderError> {
        self.close(out)
    }
}

#[derive(Deserialize)]
#[serde(transparent)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

// The wire used to be read through Value lookups. A field of another JSON
// type acts like a missing field, and duplicate keys keep their last value.
// Consume ignored values with the same parser so malformed metadata still
// fails the entire frame, before any events or decoder state are changed.
fn first_key<'de, M: MapAccess<'de>>(map: &mut M) -> Result<Option<Text<'de>>, M::Error> {
    let key: Option<Text<'de>> = map.next_key()?;
    if key
        .as_ref()
        .is_some_and(|key| key.0 == "$serde_json::private::RawValue")
    {
        return Err(de::Error::custom("serde_json raw value wrapper"));
    }
    Ok(key)
}

trait ReadJson<'de>: Default {
    fn read_map<M: MapAccess<'de>>(mut map: M) -> Result<Self, M::Error> {
        if first_key(&mut map)?.is_some() {
            map.next_value::<Parsed<()>>()?;
            while map.next_entry::<Text<'de>, Parsed<()>>()?.is_some() {}
        }
        Ok(Self::default())
    }

    fn read_seq<S: SeqAccess<'de>>(mut seq: S) -> Result<Self, S::Error> {
        while seq.next_element::<Parsed<()>>()?.is_some() {}
        Ok(Self::default())
    }

    fn read_uint(_: u64) -> Self {
        Self::default()
    }

    fn read_text<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Ok(Self::default())
    }
}

impl ReadJson<'_> for () {}

struct Parsed<T>(T);

impl<'de, T: ReadJson<'de>> Deserialize<'de> for Parsed<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct JsonVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: ReadJson<'de>> Visitor<'de> for JsonVisitor<T> {
            type Value = Parsed<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::read_map(map).map(Parsed)
            }

            fn visit_seq<S: SeqAccess<'de>>(self, seq: S) -> Result<Self::Value, S::Error> {
                T::read_seq(seq).map(Parsed)
            }

            fn visit_borrowed_str<E: de::Error>(self, text: &'de str) -> Result<Self::Value, E> {
                T::read_text(BorrowedStrDeserializer::new(text)).map(Parsed)
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
                T::read_text(StrDeserializer::new(text)).map(Parsed)
            }

            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Self::Value, E> {
                Ok(Parsed(T::read_uint(n)))
            }

            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Self::Value, E> {
                Ok(Parsed(
                    u64::try_from(n).map_or_else(|_| T::default(), T::read_uint),
                ))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Parsed(T::default()))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Parsed(T::default()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Parsed(T::default()))
            }
        }

        d.deserialize_any(JsonVisitor(std::marker::PhantomData))
    }
}

#[derive(Default)]
struct OptionalText<'a>(Option<Text<'a>>);

impl<'de> ReadJson<'de> for OptionalText<'de> {
    fn read_text<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Text::deserialize(d).map(|text| Self(Some(text)))
    }
}

#[derive(Default)]
struct Uint(Option<u64>);

impl ReadJson<'_> for Uint {
    fn read_uint(n: u64) -> Self {
        Self(Some(n))
    }
}

// A key can be present with a null or mismatched value. This matters for
// reasoning_content's alias and for the usage frame's accounting flags.
struct Present<T>(Option<T>);

impl<T> Default for Present<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: ReadJson<'de>> Deserialize<'de> for Present<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Parsed::<T>::deserialize(d).map(|Parsed(value)| Self(Some(value)))
    }
}

macro_rules! wire_object {
    ($input:lifetime, $name:ident $(<$de:lifetime>)? { $($field:ident: $type:ty $(=> $presence:ident)?),* $(,)? }) => {
        #[derive(Default)]
        struct $name $(<$de>)? {
            $($field: $type),*
        }

        impl<$input> ReadJson<$input> for $name $(<$de>)? {
            fn read_map<M: MapAccess<'de>>(mut map: M) -> Result<Self, M::Error> {
                let mut out = Self::default();
                let mut key = first_key(&mut map)?;
                while let Some(Text(name)) = key {
                    match name.as_ref() {
                        $(stringify!($field) => wire_object!(@read out.$field, map $(, $presence)?),)*
                        _ => { map.next_value::<Parsed<()>>()?; }
                    }
                    key = map.next_key()?;
                }
                Ok(out)
            }
        }
    };
    (@read $out:expr, $map:ident) => {
        $out = $map.next_value::<Parsed<_>>()?.0
    };
    (@read $out:expr, $map:ident, present) => {
        $out = $map.next_value()?
    };
}

#[cfg(feature = "http-client")]
wire_object!('de, ErrorFrame { error: Present<()> => present });

#[cfg(feature = "http-client")]
pub(crate) fn may_have_error_field(data: &str) -> bool {
    // Match HEAD's literal `"error"` gate before running the borrowed structural check.
    data.contains("\"error\"")
        && serde_json::from_str::<Parsed<ErrorFrame>>(data)
            .map_or(true, |Parsed(frame)| frame.error.0.is_some())
}

wire_object!('de, Frame<'de> {
    choices: FirstChoice<'de>,
    usage: Present<Usage> => present,
});

#[derive(Default)]
struct FirstChoice<'a>(Option<Choice<'a>>);

impl<'de> ReadJson<'de> for FirstChoice<'de> {
    fn read_seq<S: SeqAccess<'de>>(mut seq: S) -> Result<Self, S::Error> {
        let first = seq.next_element::<Parsed<Choice<'de>>>()?;
        while seq.next_element::<Parsed<()>>()?.is_some() {}
        Ok(Self(first.map(|Parsed(choice)| choice)))
    }
}

wire_object!('de, Choice<'de> {
    delta: Delta<'de>,
    finish_reason: OptionalText<'de>,
});

wire_object!('de, Delta<'de> {
    reasoning_content: Present<OptionalText<'de>> => present,
    reasoning: OptionalText<'de>,
    content: OptionalText<'de>,
    tool_calls: ToolCalls<'de>,
});

#[derive(Default)]
struct ToolCalls<'a>(Vec<ToolDelta<'a>>);

impl<'de> ReadJson<'de> for ToolCalls<'de> {
    fn read_seq<S: SeqAccess<'de>>(mut seq: S) -> Result<Self, S::Error> {
        let mut tools = Vec::new();
        while let Some(Parsed(tool)) = seq.next_element()? {
            tools.push(tool);
        }
        Ok(Self(tools))
    }
}

wire_object!('de, ToolDelta<'de> {
    index: Uint,
    id: OptionalText<'de>,
    extra_content: ExtraContent<'de>,
    function: Function<'de>,
});

wire_object!('de, ExtraContent<'de> { google: Google<'de> });
wire_object!('de, Google<'de> { thought_signature: OptionalText<'de> });
wire_object!('de, Function<'de> { name: OptionalText<'de>, arguments: OptionalText<'de> });

wire_object!('de, Usage {
    prompt_tokens: Uint,
    completion_tokens: Uint,
    prompt_tokens_details: PromptDetails,
    completion_tokens_details: CompletionDetails,
});

wire_object!('de, PromptDetails { cached_tokens: Uint, cache_creation_tokens: Uint });
wire_object!('de, CompletionDetails { reasoning_tokens: Uint });

impl Usage {
    fn normalize(self) -> TokenUsage {
        let cache_read = self.prompt_tokens_details.cached_tokens.0.unwrap_or(0);
        let cache_write = self
            .prompt_tokens_details
            .cache_creation_tokens
            .0
            .unwrap_or(0);
        let reasoning = self.completion_tokens_details.reasoning_tokens.0;
        TokenUsage {
            input: self
                .prompt_tokens
                .0
                .unwrap_or(0)
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            output: self.completion_tokens.0.unwrap_or(0),
            reasoning: reasoning.unwrap_or(0),
            cache_read,
            cache_write,
            reasoning_unknown: reasoning.is_none(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn unescaped_text_borrows_and_escaped_text_decodes() {
        for (wire, borrowed, expected) in [
            (r#""plain""#, true, "plain"),
            (r#""\n\t\u263a\\\"""#, false, "\n\t☺\\\""),
        ] {
            let Parsed(OptionalText(Some(Text(text)))) =
                serde_json::from_str::<Parsed<OptionalText<'_>>>(wire).unwrap()
            else {
                panic!("expected text");
            };
            assert_eq!(matches!(text, Cow::Borrowed(_)), borrowed);
            assert_eq!(text, expected);
        }
    }
}
