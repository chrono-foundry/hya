pub use crate::bundle::ChatParamsScope;
use crate::provider::{CompletionRequest, ReasoningEffort};
use crate::tool::host_runtime::HostError;
use futures::future::BoxFuture;
use hya_domain::domain::{
    AgentName, Message, MessageId, ModelRef, SessionId, ToolName, ToolSchema,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub struct ChatParamsContext {
    pub session: SessionId,
    pub root_session: SessionId,
    pub agent: Option<AgentName>,
    pub message: MessageId,
}
#[derive(Default)]
pub struct ChatParamsScalarPatch {
    pub model: Option<ModelRef>,
    pub system: Option<Option<String>>,
    pub temperature: Option<Option<f32>>,
    pub max_output_tokens: Option<Option<u32>>,
    pub reasoning: Option<Option<ReasoningEffort>>,
    pub headers: Option<BTreeMap<String, String>>,
}

pub struct ChatParamsState<'a> {
    request: &'a mut CompletionRequest,
    edits: ChatParamsEdits,
    pub(super) fixed_model: bool,
    pub(super) ignored_model: bool,
    pub(super) protect_effort: bool,
    pub(super) ignored_effort: bool,
    pub(super) required_tools: Option<&'a [ToolName]>,
    pub(super) ignored_tools: bool,
}
#[derive(Default)]
pub struct ChatParamsEdits {
    history: Option<Vec<Message>>,
    last: Vec<(usize, Option<Message>)>,
    pub tools: Option<Vec<ToolSchema>>,
    pub untracked: bool,
}
impl ChatParamsEdits {
    pub fn unchanged_messages(&self, len: usize) -> Option<usize> {
        (!(self.untracked || self.history.is_some()))
            .then(|| self.last.iter().map(|(p, _)| *p).min().unwrap_or(len))
    }
    pub fn restore_messages(self, patched: Vec<Message>) -> Vec<Message> {
        let mut msgs = self.history.unwrap_or(patched);
        for (prefix, last) in self.last.into_iter().rev() {
            msgs.truncate(prefix);
            msgs.extend(last);
        }
        msgs
    }
}
pub trait ChatParamsHook: Send + Sync {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        ctx: &'a ChatParamsContext,
        st: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()>;
}
impl<'a> ChatParamsState<'a> {
    pub fn new(request: &'a mut CompletionRequest) -> Self {
        Self {
            request,
            edits: ChatParamsEdits::default(),
            fixed_model: false,
            ignored_model: false,
            protect_effort: false,
            ignored_effort: false,
            required_tools: None,
            ignored_tools: false,
        }
    }
    pub fn request(&self) -> &CompletionRequest {
        self.request
    }
    pub fn replace_messages(&mut self, scope: ChatParamsScope, repl: Vec<Message>) {
        let msgs = &mut self.request.messages;
        match scope {
            ChatParamsScope::ParamsOnly => {}
            ChatParamsScope::LastMessage => {
                let last = msgs.pop();
                if self.edits.history.is_none() {
                    self.edits.last.push((msgs.len(), last));
                }
                msgs.extend(repl);
            }
            ChatParamsScope::FullHistory => {
                self.edits
                    .history
                    .get_or_insert(std::mem::replace(msgs, repl));
            }
        }
    }
    pub fn replace_tools(&mut self, repl: Vec<ToolSchema>) {
        if let Some(required) = self.required_tools {
            if !valid_tool_reduction(&self.request.tools, &repl, required) {
                self.ignored_tools = true;
                return;
            }
            if repl.len() == self.request.tools.len() {
                return;
            }
        }
        self.edits
            .tools
            .get_or_insert(std::mem::replace(&mut self.request.tools, repl));
    }
    pub(crate) fn restrict_tools(&self) -> bool {
        self.required_tools.is_some()
    }

    /// Decode tools separately so a malformed declaration cannot discard
    /// independent fields (including the hook's system prompt).
    pub(crate) fn take_tool_patch(
        &mut self,
        fields: &mut Map<String, Value>,
    ) -> Option<Vec<ToolSchema>> {
        let value = fields.remove("tools")?;
        match serde_json::from_value(value) {
            Ok(tools) => Some(tools),
            Err(_) => {
                self.ignored_tools = true;
                None
            }
        }
    }
    /// Filter before decoding, so an invalid protected field cannot discard
    /// independent edits from the same hook.
    pub(crate) fn ignore_effort_patch(&mut self) -> bool {
        self.ignored_effort |= self.protect_effort;
        self.protect_effort
    }

    pub fn patch_scalars(&mut self, p: ChatParamsScalarPatch) {
        let r = &mut self.request;
        if let Some(v) = p.model
            && v != r.model
        {
            if self.fixed_model {
                self.ignored_model = true;
            } else if !self.protect_effort {
                r.model = v;
            } else {
                let split = v.as_str().split_once('#');
                let base = split.map_or(v.as_str(), |(m, _)| m);
                let same = r
                    .model
                    .as_str()
                    .split_once('#')
                    .map_or(r.model.as_str(), |(m, _)| m)
                    == base;
                self.ignored_effort |= split.is_some() || same;
                if !same {
                    r.model = match split {
                        Some((m, _)) => ModelRef::new(m),
                        None => v,
                    };
                }
            }
        }
        if let Some(v) = p.system {
            r.system = v;
        }
        if let Some(v) = p.headers {
            r.headers = v;
        }
        r.temperature = p.temperature.unwrap_or(r.temperature);
        r.max_output_tokens = p.max_output_tokens.unwrap_or(r.max_output_tokens);
        if self.protect_effort {
            self.ignored_effort |= p.reasoning.is_some_and(|next| next != r.reasoning);
        } else {
            r.reasoning = p.reasoning.unwrap_or(r.reasoning);
        }
    }
    pub fn project(&self, scope: ChatParamsScope, fields: &[String]) -> Value {
        let mut m = self.scalar_params();
        self.add_history_if(scope, &mut m, |k| {
            fields.is_empty() || fields.iter().any(|f| f == k)
        });
        m.retain(|k, _| fields.is_empty() || fields.contains(k));
        Value::Object(m)
    }
    pub fn apply_patch(&mut self, scope: ChatParamsScope, patch: Value) -> Result<(), HostError> {
        self.apply_native_patch(scope, &Map::new(), patch)
    }
    pub(super) fn finish(self) -> ChatParamsEdits {
        self.edits
    }
    pub(super) fn scalar_params(&self) -> Map<String, Value> {
        let r = &self.request;
        let Value::Object(m) = json!({ "model": r.model, "system": r.system, "temperature": r.temperature, "max_output_tokens": r.max_output_tokens, "reasoning_effort": r.reasoning.map(ReasoningEffort::as_str), "extra": r.headers })
        else {
            unreachable!()
        };
        m
    }
    pub(super) fn add_history_if(
        &self,
        scope: ChatParamsScope,
        m: &mut Map<String, Value>,
        wants: impl Fn(&str) -> bool,
    ) {
        if wants("messages")
            && let Some(v) = scope.messages(&self.request.messages)
        {
            m.insert("messages".into(), json!(v));
        }
        if wants("tools")
            && let Some(v) = scope.tools(&self.request.tools)
        {
            m.insert("tools".into(), json!(v));
        }
    }
    pub(super) fn apply_native_patch(
        &mut self,
        scope: ChatParamsScope,
        prev: &Map<String, Value>,
        outcome: Value,
    ) -> Result<(), HostError> {
        let Value::Object(mut p) = outcome else {
            return Err(HostError::InvalidInput(
                "chat.params outcome must be an object".into(),
            ));
        };
        p.retain(|k, v| prev.get(k) != Some(v));
        if p.contains_key("top_p") {
            return Err(HostError::InvalidInput(
                "chat.params top_p is not supported".into(),
            ));
        }
        if scope
            .messages(&self.request.messages)
            .is_none_or(|m| same_slice(p.get("messages"), m))
        {
            p.remove("messages");
        }
        if scope
            .tools(&self.request.tools)
            .is_none_or(|t| same_slice(p.get("tools"), t))
        {
            p.remove("tools");
        }
        if p.contains_key("reasoning_effort") && self.ignore_effort_patch() {
            p.remove("reasoning_effort");
        }
        let reasoning = take::<Option<String>>(&mut p, "reasoning_effort")?
            .map(|o| {
                o.map(|l| {
                    ReasoningEffort::parse(&l).ok_or_else(|| {
                        HostError::InvalidInput(format!(
                            "invalid chat.params reasoning_effort: {l}"
                        ))
                    })
                })
                .transpose()
            })
            .transpose()?;
        let scalar = ChatParamsScalarPatch {
            model: take(&mut p, "model")?,
            system: take(&mut p, "system")?,
            temperature: take(&mut p, "temperature")?,
            max_output_tokens: take(&mut p, "max_output_tokens")?,
            reasoning,
            headers: take(&mut p, "extra")?,
        };
        let messages: Option<Vec<Message>> = take(&mut p, "messages")?;
        let tools = if self.restrict_tools() {
            self.take_tool_patch(&mut p)
        } else {
            take(&mut p, "tools")?
        };
        if scope == ChatParamsScope::LastMessage && messages.as_ref().is_some_and(|m| m.len() > 1) {
            return Err(HostError::InvalidInput(
                "last_message patch exceeds one message".into(),
            ));
        }
        self.patch_scalars(scalar);
        if let Some(m) = messages {
            self.replace_messages(scope, m);
        }
        if let Some(t) = tools {
            self.replace_tools(t);
        }
        Ok(())
    }
}
/// The writable view can only shrink. Compare whole declarations so a
/// matching name cannot smuggle in a different schema or description.
pub fn valid_tool_reduction(
    before: &[ToolSchema],
    after: &[ToolSchema],
    required: &[ToolName],
) -> bool {
    let mut rest = after;
    for declaration in before {
        if rest.first() == Some(declaration) {
            rest = &rest[1..];
        } else if required.contains(&declaration.name) {
            return false;
        }
    }
    rest.is_empty()
}

fn same_slice<T: Serialize>(v: Option<&Value>, orig: &[T]) -> bool {
    v.and_then(Value::as_array).is_some_and(|xs| {
        xs.len() == orig.len() && xs.iter().zip(orig).all(|(a, b)| *a == json!(b))
    })
}
fn take<T: serde::de::DeserializeOwned>(
    p: &mut Map<String, Value>,
    k: &str,
) -> Result<Option<T>, HostError> {
    p.remove(k)
        .map(|v| {
            T::deserialize(v).map_err(|e| HostError::InvalidInput(format!("chat.params {k}: {e}")))
        })
        .transpose()
}
