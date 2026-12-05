//! The persisted request digest's compact, lexically ordered JSON encoding.

use std::io::{self, Write};

use hya_native_v3_wire::domain::{Message, Part, TokenUsage, ToolPartState, ToolSchema};
use hya_provider::CompletionRequest;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone)]
struct HashWriter {
    hash: Sha256,
    pending: [u8; 1024],
    len: usize,
}

impl HashWriter {
    fn bytes(&mut self, bytes: &[u8]) {
        if bytes.len() >= self.pending.len() - self.len {
            self.drain();
        }
        if bytes.len() >= self.pending.len() {
            self.hash.update(bytes);
        } else {
            self.pending[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }
    }

    fn drain(&mut self) {
        self.hash.update(&self.pending[..self.len]);
        self.len = 0;
    }

    fn string(&mut self, text: &str) -> serde_json::Result<()> {
        self.bytes(b"\"");
        let mut start = 0;
        let bytes = text.as_bytes();
        while let Some(offset) = escape_offset(&bytes[start..]) {
            let index = start + offset;
            self.bytes(&bytes[start..index]);
            match bytes[index] {
                b'"' => self.bytes(b"\\\""),
                b'\\' => self.bytes(b"\\\\"),
                b'\x08' => self.bytes(b"\\b"),
                b'\x0c' => self.bytes(b"\\f"),
                b'\n' => self.bytes(b"\\n"),
                b'\r' => self.bytes(b"\\r"),
                b'\t' => self.bytes(b"\\t"),
                byte => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let escaped = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[usize::from(byte >> 4)],
                        HEX[usize::from(byte & 0x0f)],
                    ];
                    self.bytes(&escaped);
                }
            }
            start = index + 1;
        }
        self.bytes(&bytes[start..]);
        self.bytes(b"\"");
        Ok(())
    }

    fn value(&mut self, value: &Value) -> serde_json::Result<()> {
        match value {
            Value::String(text) => self.string(text)?,
            Value::Array(values) => self.array(values, Self::value)?,
            Value::Object(entries) => {
                self.bytes(b"{");
                let mut first = true;
                let mut entry = |(key, value): (&String, &Value)| {
                    if !first {
                        self.bytes(b",");
                    }
                    first = false;
                    self.string(key)?;
                    self.bytes(b":");
                    self.value(value)
                };
                if entries.keys().is_sorted() {
                    entries.iter().try_for_each(entry)?;
                } else {
                    // Sort references on the stack. Wide JSON objects use repeated
                    // selection to keep temporary storage independent of input.
                    const STACK_KEYS: usize = 32;
                    if entries.len() <= STACK_KEYS {
                        let mut sorted = [None; STACK_KEYS];
                        for (slot, pair) in sorted.iter_mut().zip(entries) {
                            *slot = Some(pair);
                        }
                        sorted[..entries.len()]
                            .sort_unstable_by_key(|pair| pair.map(|(key, _)| key));
                        sorted.into_iter().flatten().try_for_each(entry)?;
                    } else {
                        let mut previous = None;
                        for _ in 0..entries.len() {
                            if let Some(pair) = entries
                                .iter()
                                .filter(|(key, _)| previous.is_none_or(|previous| *key > previous))
                                .min_by_key(|(key, _)| *key)
                            {
                                entry(pair)?;
                                previous = Some(pair.0);
                            }
                        }
                    }
                }
                self.bytes(b"}");
            }
            _ => self.scalar(value)?,
        }
        Ok(())
    }

    fn scalar(&mut self, value: &impl Serialize) -> serde_json::Result<()> {
        serde_json::to_writer(self, value)
    }

    fn array<T>(
        &mut self,
        values: &[T],
        mut item: impl FnMut(&mut Self, &T) -> serde_json::Result<()>,
    ) -> serde_json::Result<()> {
        self.bytes(b"[");
        for (index, value) in values.iter().enumerate() {
            if index != 0 {
                self.bytes(b",");
            }
            item(self, value)?;
        }
        self.bytes(b"]");
        Ok(())
    }
}

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn escapes(byte: &u8) -> bool {
    *byte < 0x20 || matches!(*byte, b'"' | b'\\')
}

#[cfg(target_arch = "x86_64")]
fn escape_offset(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_max_epu8, _mm_movemask_epi8, _mm_or_si128,
        _mm_set1_epi8,
    };

    let (blocks, tail) = bytes.as_chunks::<16>();
    let controls = 0x1f;
    // x86-64 guarantees SSE2. Every load reads one in-bounds 16-byte block
    // and the unaligned load accepts any address.
    unsafe {
        let controls = _mm_set1_epi8(controls);
        let quotes = _mm_set1_epi8(b'"' as i8);
        let backslash = _mm_set1_epi8(b'\\' as i8);
        for (index, block) in blocks.iter().enumerate() {
            let bytes = _mm_loadu_si128(block.as_ptr().cast::<__m128i>());
            let ctl = _mm_cmpeq_epi8(_mm_max_epu8(bytes, controls), controls);
            let punct = _mm_or_si128(
                _mm_cmpeq_epi8(bytes, quotes),
                _mm_cmpeq_epi8(bytes, backslash),
            );
            let mask = _mm_movemask_epi8(_mm_or_si128(ctl, punct));
            if mask != 0 {
                return Some(index * 16 + mask.trailing_zeros() as usize);
            }
        }
    }
    tail.iter()
        .position(escapes)
        .map(|offset| blocks.len() * 16 + offset)
}

#[cfg(not(target_arch = "x86_64"))]
fn escape_offset(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(escapes)
}

// The typed wrappers spell out the persisted JSON field order. Serde handles
// scalar wire types, and Value objects can have arbitrary insertion order.
struct Object<'a> {
    writer: &'a mut HashWriter,
    first: bool,
}

impl<'a> Object<'a> {
    fn new(writer: &'a mut HashWriter) -> Self {
        writer.bytes(b"{");
        Self {
            writer,
            first: true,
        }
    }

    fn field(
        &mut self,
        key: &'static [u8],
        encode: impl FnOnce(&mut HashWriter) -> serde_json::Result<()>,
    ) -> serde_json::Result<()> {
        if !self.first {
            self.writer.bytes(b",");
        }
        self.first = false;
        self.writer.bytes(b"\"");
        self.writer.bytes(key);
        self.writer.bytes(b"\":");
        encode(self.writer)
    }

    fn end(self) {
        self.writer.bytes(b"}");
    }
}

fn tool(writer: &mut HashWriter, tool: &ToolSchema) -> serde_json::Result<()> {
    let ToolSchema {
        description,
        input_schema,
        name,
        output_schema,
    } = tool;
    let mut obj = Object::new(writer);
    obj.field(b"description", |w| w.string(description))?;
    obj.field(b"input_schema", |w| w.value(input_schema))?;
    obj.field(b"name", |w| w.string(name.as_str()))?;
    if let Some(schema) = output_schema {
        obj.field(b"output_schema", |w| w.value(schema))?;
    }
    obj.end();
    Ok(())
}

fn usage(writer: &mut HashWriter, usage: &TokenUsage) -> serde_json::Result<()> {
    let TokenUsage {
        cache_read,
        cache_write,
        input,
        output,
        reasoning,
        reasoning_unknown,
    } = usage;
    let mut obj = Object::new(writer);
    obj.field(b"cache_read", |w| w.scalar(cache_read))?;
    obj.field(b"cache_write", |w| w.scalar(cache_write))?;
    obj.field(b"input", |w| w.scalar(input))?;
    obj.field(b"output", |w| w.scalar(output))?;
    obj.field(b"reasoning", |w| w.scalar(reasoning))?;
    if *reasoning_unknown {
        obj.field(b"reasoning_unknown", |w| w.scalar(&true))?;
    }
    obj.end();
    Ok(())
}

fn tool_state(writer: &mut HashWriter, state: &ToolPartState) -> serde_json::Result<()> {
    let mut obj = Object::new(writer);
    match state {
        ToolPartState::Pending { input } | ToolPartState::Running { input } => {
            obj.field(b"input", |w| w.value(input))?;
            let phase = if matches!(state, ToolPartState::Pending { .. }) {
                "pending"
            } else {
                "running"
            };
            obj.field(b"phase", |w| w.string(phase))?;
        }
        ToolPartState::Completed {
            input,
            output,
            time_ms,
        } => {
            obj.field(b"input", |w| w.value(input))?;
            obj.field(b"output", |w| w.value(output))?;
            obj.field(b"phase", |w| w.string("completed"))?;
            obj.field(b"time_ms", |w| w.scalar(time_ms))?;
        }
        ToolPartState::Error {
            input,
            message,
            value,
        } => {
            obj.field(b"input", |w| w.value(input))?;
            obj.field(b"message", |w| w.string(message))?;
            obj.field(b"phase", |w| w.string("error"))?;
            if let Some(value) = value {
                obj.field(b"value", |w| w.value(value))?;
            }
        }
    }
    obj.end();
    Ok(())
}

fn part(writer: &mut HashWriter, part: &Part) -> serde_json::Result<()> {
    let mut obj = Object::new(writer);
    match part {
        Part::Text { id, text } => {
            obj.field(b"id", |w| w.scalar(id))?;
            obj.field(b"text", |w| w.string(text))?;
            obj.field(b"type", |w| w.string("text"))?;
        }
        Part::Reasoning {
            id,
            text,
            provider_data,
        } => {
            obj.field(b"id", |w| w.scalar(id))?;
            if let Some(data) = provider_data {
                obj.field(b"provider_data", |w| w.value(data))?;
            }
            obj.field(b"text", |w| w.string(text))?;
            obj.field(b"type", |w| w.string("reasoning"))?;
        }
        Part::Media {
            id,
            media_type,
            data,
            filename,
        } => {
            obj.field(b"data", |w| w.string(data))?;
            if let Some(name) = filename {
                obj.field(b"filename", |w| w.string(name))?;
            }
            obj.field(b"id", |w| w.scalar(id))?;
            obj.field(b"media_type", |w| w.string(media_type))?;
            obj.field(b"type", |w| w.string("media"))?;
        }
        Part::Tool {
            id,
            call_id,
            name,
            state,
            provider_data,
        } => {
            obj.field(b"call_id", |w| w.scalar(call_id))?;
            obj.field(b"id", |w| w.scalar(id))?;
            obj.field(b"name", |w| w.string(name.as_str()))?;
            if let Some(data) = provider_data {
                obj.field(b"provider_data", |w| w.value(data))?;
            }
            obj.field(b"state", |w| tool_state(w, state))?;
            obj.field(b"type", |w| w.string("tool"))?;
        }
    }
    obj.end();
    Ok(())
}

fn message(writer: &mut HashWriter, message: &Message) -> serde_json::Result<()> {
    let mut obj = Object::new(writer);
    match message {
        Message::User { id, parts } => {
            obj.field(b"id", |w| w.scalar(id))?;
            obj.field(b"parts", |w| w.array(parts, part))?;
            obj.field(b"role", |w| w.string("user"))?;
        }
        Message::Assistant {
            id,
            agent,
            model,
            parts,
            last_step_start,
            last_round,
            finish,
            tokens,
        } => {
            obj.field(b"agent", |w| w.string(agent.as_str()))?;
            if let Some(finish) = finish {
                obj.field(b"finish", |w| w.scalar(finish))?;
            }
            obj.field(b"id", |w| w.scalar(id))?;
            if let Some(last_round) = last_round {
                obj.field(b"last_round", |w| usage(w, last_round))?;
            }
            if let Some(start) = last_step_start {
                obj.field(b"last_step_start", |w| w.scalar(start))?;
            }
            obj.field(b"model", |w| w.string(model.as_str()))?;
            obj.field(b"parts", |w| w.array(parts, part))?;
            obj.field(b"role", |w| w.string("assistant"))?;
            if let Some(tokens) = tokens {
                obj.field(b"tokens", |w| usage(w, tokens))?;
            }
        }
        Message::System { id, content } => {
            obj.field(b"content", |w| w.string(content))?;
            obj.field(b"id", |w| w.scalar(id))?;
            obj.field(b"role", |w| w.string("system"))?;
        }
    }
    obj.end();
    Ok(())
}

fn start(request: &CompletionRequest) -> serde_json::Result<HashWriter> {
    let mut writer = HashWriter {
        hash: Sha256::new(),
        pending: [0; 1024],
        len: 0,
    };
    writer.bytes(b"[");
    match &request.system {
        Some(system) => writer.string(system)?,
        None => writer.bytes(b"null"),
    }
    writer.bytes(b",");
    writer.array(&request.tools, tool)?;
    writer.bytes(b",[");
    Ok(writer)
}

fn append(writer: &mut HashWriter, messages: &[Message], from: usize) -> serde_json::Result<()> {
    for (index, item) in messages.iter().enumerate() {
        if from != 0 || index != 0 {
            writer.bytes(b",");
        }
        message(writer, item)?;
    }
    Ok(())
}

fn finish(mut writer: HashWriter, messages: &[Message], from: usize) -> serde_json::Result<String> {
    append(&mut writer, &messages[from..], from)?;
    writer.bytes(b"]]");
    writer.drain();
    Ok(format!("{:x}", writer.hash.finalize()))
}

pub(super) fn hash(request: &CompletionRequest) -> serde_json::Result<String> {
    finish(start(request)?, &request.messages, 0)
}

#[derive(Default)]
pub(super) struct HashCheckpoint {
    prefix: Option<Checkpoint>,
}

struct Checkpoint {
    system: Option<String>,
    prompt_revision: u64,
    messages: usize,
    writer: HashWriter,
}

impl HashCheckpoint {
    pub(super) fn invalidate_from(&mut self, index: usize) {
        if self
            .prefix
            .as_ref()
            .is_some_and(|prefix| index < prefix.messages)
        {
            self.prefix = None;
        }
    }

    pub(super) fn hash(
        &mut self,
        request: &CompletionRequest,
        prompt_revision: Option<u64>,
        cut: usize,
    ) -> serde_json::Result<String> {
        let Some(prompt_revision) = prompt_revision else {
            return hash(request);
        };
        if self.prefix.as_ref().is_none_or(|prefix| {
            prefix.prompt_revision != prompt_revision
                || prefix.system != request.system
                || prefix.messages > cut
        }) {
            self.prefix = Some(Checkpoint {
                writer: start(request)?,
                system: request.system.clone(),
                prompt_revision,
                messages: 0,
            });
        }
        let Some(prefix) = &mut self.prefix else {
            unreachable!("the prefix was initialized above")
        };
        if prefix.messages != 0 {
            use hya_native_v3_wire::domain::bench::phase;
            phase::count(phase::REQUEST_HASH_PREFIX_HITS, 1);
        }
        append(
            &mut prefix.writer,
            &request.messages[prefix.messages..cut],
            prefix.messages,
        )?;
        prefix.messages = cut;
        finish(prefix.writer.clone(), &request.messages, cut)
    }
}
