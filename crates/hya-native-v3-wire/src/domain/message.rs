//! Message / Part tagged unions, finish classifications, and token counters.

use serde::{Deserialize, Serialize};

use crate::domain::ids::{MessageId, PartId, ToolCallId};
use crate::domain::model::{AgentName, ModelRef, ToolName};

pub_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    Role { User, Assistant, System };

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    FinishReason { Stop, ToolCalls, Length, Cancelled, Error };

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    FinishCause {
        UserCancel, Shutdown, LeaderFailed, Interrupted, ProviderError, Archived,
        #[serde(other)] Other,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    UsagePurpose { Turn, Title, Compaction, #[serde(other)] Other };

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "phase", rename_all = "snake_case")]
    ToolPartState {
        Pending { input: serde_json::Value },
        Running { input: serde_json::Value },
        Completed { input: serde_json::Value, output: serde_json::Value, time_ms: u64 },
        Error {
            input: serde_json::Value, message: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] value: Option<serde_json::Value>,
        },
    };

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    Part {
        Text { id: PartId, text: String },
        Reasoning {
            id: PartId, text: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] provider_data: Option<serde_json::Value>,
        },
        Media {
            id: PartId, media_type: String, data: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] filename: Option<String>,
        },
        Tool {
            id: PartId, call_id: ToolCallId, name: ToolName, state: ToolPartState,
            #[serde(default, skip_serializing_if = "Option::is_none")] provider_data: Option<serde_json::Value>,
        },
    };

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "role", rename_all = "snake_case")]
    Message {
        User { id: MessageId, parts: Vec<Part> },
        Assistant {
            id: MessageId, agent: AgentName, model: ModelRef, parts: Vec<Part>,
            #[serde(default, skip_serializing_if = "Option::is_none")] last_step_start: Option<usize>,
            #[serde(default, skip_serializing_if = "Option::is_none")] last_round: Option<TokenUsage>,
            #[serde(default, skip_serializing_if = "Option::is_none")] finish: Option<FinishReason>,
            #[serde(default, skip_serializing_if = "Option::is_none")] tokens: Option<TokenUsage>,
        },
        System { id: MessageId, content: String },
    };
}

pub_struct! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    TokenUsage {
        #[serde(default, alias = "prompt")] input: u64,
        #[serde(default, alias = "completion")] output: u64,
        #[serde(default)] reasoning: u64,
        #[serde(default)] cache_read: u64,
        #[serde(default)] cache_write: u64,
        #[serde(default, skip_serializing_if = "is_false")] reasoning_unknown: bool,
    };
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(v: &bool) -> bool {
    !*v
}

impl TokenUsage {
    /// True when every counter is zero.
    #[must_use]
    pub fn is_zero(self) -> bool {
        (self.input | self.output | self.reasoning | self.cache_read | self.cache_write) == 0
    }
    /// Whole prompt size: `input + cache_read + cache_write`.
    #[must_use]
    pub fn prompt(self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
    /// Take the per-field maximum with another cumulative sample.
    pub fn merge(&mut self, o: Self) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.reasoning = self.reasoning.max(o.reasoning);
        self.cache_read = self.cache_read.max(o.cache_read);
        self.cache_write = self.cache_write.max(o.cache_write);
        self.reasoning_unknown |= o.reasoning_unknown;
    }
    /// Saturating sum with another round's usage.
    pub fn add(&mut self, o: Self) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.reasoning = self.reasoning.saturating_add(o.reasoning);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.reasoning_unknown |= o.reasoning_unknown;
    }
}

impl Message {
    /// Id of this message, whatever its role.
    #[must_use]
    pub const fn id(&self) -> MessageId {
        match self {
            Self::User { id, .. } | Self::Assistant { id, .. } | Self::System { id, .. } => *id,
        }
    }
}
