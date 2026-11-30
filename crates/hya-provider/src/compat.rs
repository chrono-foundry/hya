//! Wire-level model cost and compatibility metadata shared across Native ABI v2.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Pricing in USD per million tokens.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCost {
    /// Input token price.
    pub input: f64,
    /// Output token price.
    pub output: f64,
    /// Price of cached input.
    pub cache_read: Option<f64>,
    /// Price of writing cache entries.
    pub cache_write: Option<f64>,
}

/// Chat Completions field used to replay reasoning.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningField {
    /// Use `reasoning_content`.
    ReasoningContent,
    /// Use `reasoning`.
    Reasoning,
    /// Omit reasoning from the request.
    None,
}

/// Chat Completions field used for the output token limit.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    /// Use `max_tokens`.
    MaxTokens,
    /// Use `max_completion_tokens`.
    MaxCompletionTokens,
}

/// Wire overrides for a particular provider or model.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCompat {
    /// Field receiving replayed reasoning.
    pub reasoning_field: Option<ReasoningField>,
    /// Include an empty reasoning field even without reasoning in history.
    pub require_reasoning_replay: Option<bool>,
    /// Field receiving the output token cap.
    pub max_tokens_field: Option<MaxTokensField>,
    /// Whether to send stream options requesting usage.
    pub supports_stream_options: Option<bool>,
    /// Whether to send instructions using the developer role.
    pub supports_developer_role: Option<bool>,
    /// Extra completion headers.
    pub headers: BTreeMap<String, String>,
}

impl ModelCompat {
    /// Apply explicitly set fields from the higher-precedence declaration.
    pub fn overlay(&mut self, higher: &Self) {
        self.reasoning_field = higher.reasoning_field.or(self.reasoning_field);
        self.require_reasoning_replay = higher
            .require_reasoning_replay
            .or(self.require_reasoning_replay);
        self.max_tokens_field = higher.max_tokens_field.or(self.max_tokens_field);
        self.supports_stream_options = higher
            .supports_stream_options
            .or(self.supports_stream_options);
        self.supports_developer_role = higher
            .supports_developer_role
            .or(self.supports_developer_role);
        self.headers.extend(higher.headers.clone());
    }
}
