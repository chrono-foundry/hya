//! Session-level token usage fold keyed by serving model and purpose.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::message::{TokenUsage, UsagePurpose};
use crate::domain::model::ModelRef;

/// Model key used for legacy usage predating per-round attribution.
pub const UNATTRIBUTED_MODEL: &str = "unattributed";

pub_struct! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    UsageTotals {
        #[serde(default)] input: u64,
        #[serde(default)] cache_read: u64,
        #[serde(default)] cache_write: u64,
        #[serde(default)] output: u64,
        #[serde(default)] reasoning: u64,
        #[serde(default)] reasoning_unknown_output: u64,
        #[serde(default)] rounds: u64,
    };
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    OutputSplit { thinking: u64, visible: u64, unknown: u64 };
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    SessionUsage {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] by_model: BTreeMap<ModelRef, UsageTotals>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] by_purpose: BTreeMap<UsagePurpose, UsageTotals>,
    };
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    MessageUsage {
        model: ModelRef,
        tokens: TokenUsage,
        rounds: u32,
        #[serde(default)] last_round: TokenUsage,
    };
}

impl OutputSplit {
    /// Thinking output, or `None` when any contributing call's split is unknown.
    #[must_use]
    pub fn thinking_exact(self) -> Option<u64> {
        (self.unknown == 0).then_some(self.thinking)
    }
    /// Visible output, or `None` when any contributing call's split is unknown.
    #[must_use]
    pub fn visible_exact(self) -> Option<u64> {
        (self.unknown == 0).then_some(self.visible)
    }
}

impl UsageTotals {
    /// Fold one attributed provider call.
    pub fn add_round(&mut self, t: &TokenUsage) {
        self.input = self.input.saturating_add(t.input);
        self.cache_read = self.cache_read.saturating_add(t.cache_read);
        self.cache_write = self.cache_write.saturating_add(t.cache_write);
        self.output = self.output.saturating_add(t.output);
        if t.reasoning_unknown {
            self.reasoning_unknown_output = self.reasoning_unknown_output.saturating_add(t.output);
        } else {
            self.reasoning = self.reasoning.saturating_add(t.reasoning.min(t.output));
        }
        self.rounds = self.rounds.saturating_add(1);
    }

    /// Add another total.
    pub fn merge(&mut self, o: &UsageTotals) {
        self.input = self.input.saturating_add(o.input);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.output = self.output.saturating_add(o.output);
        self.reasoning = self.reasoning.saturating_add(o.reasoning);
        self.reasoning_unknown_output = self
            .reasoning_unknown_output
            .saturating_add(o.reasoning_unknown_output);
        self.rounds = self.rounds.saturating_add(o.rounds);
    }

    /// Whole prompt: `input + cache_read + cache_write`.
    #[must_use]
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// Split `output` into thinking, visible, and unknown-split tokens.
    #[must_use]
    pub fn output_split(&self) -> OutputSplit {
        let known = self.output.saturating_sub(self.reasoning_unknown_output);
        let thinking = self.reasoning.min(known);
        OutputSplit {
            thinking,
            visible: known - thinking,
            unknown: self.output - known,
        }
    }
}

impl SessionUsage {
    /// True when no usage has been folded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_model.is_empty() && self.by_purpose.is_empty()
    }
    /// Fold one attributed provider call.
    pub fn record(&mut self, model: &ModelRef, purpose: UsagePurpose, tokens: &TokenUsage) {
        self.by_model
            .entry(model.clone())
            .or_default()
            .add_round(tokens);
        self.by_purpose
            .entry(purpose)
            .or_default()
            .add_round(tokens);
    }
    /// Grand total over every model.
    #[must_use]
    pub fn total(&self) -> UsageTotals {
        let mut t = UsageTotals::default();
        for v in self.by_model.values() {
            t.merge(v);
        }
        t
    }
    /// Add another session's fold into this one.
    pub fn merge(&mut self, other: &SessionUsage) {
        for (m, v) in &other.by_model {
            self.by_model.entry(m.clone()).or_default().merge(v);
        }
        for (p, v) in &other.by_purpose {
            self.by_purpose.entry(*p).or_default().merge(v);
        }
    }
}

impl MessageUsage {
    /// Start from the message's first recorded round.
    #[must_use]
    pub fn first(model: &ModelRef, tokens: &TokenUsage) -> Self {
        Self {
            model: model.clone(),
            tokens: *tokens,
            rounds: 1,
            last_round: *tokens,
        }
    }
    /// Add a later round; the latest round's model wins.
    pub fn add(&mut self, model: &ModelRef, tokens: &TokenUsage) {
        self.model = model.clone();
        self.tokens.add(*tokens);
        self.rounds = self.rounds.saturating_add(1);
        self.last_round = *tokens;
    }
}
