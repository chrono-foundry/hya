//! Side provider calls (session titles): the model a fixed system agent
//! uses, the call's text, and the usage it reports.

use std::sync::Arc;

use futures::StreamExt as _;
use hya_proto::{Event, ModelRef, TokenUsage};
use hya_provider::{EventStream, ProviderError, ReasoningEffort};

/// Prompt, model, and reasoning of one side call; `None` fields leave the
/// caller's fallback in place.
#[derive(Clone, Debug, Default)]
pub struct SideCallOptions {
    /// System prompt of the call.
    pub system: Option<String>,
    /// Model of the call; the caller's fallback when `None`.
    pub model: Option<ModelRef>,
    /// Reasoning effort for capable models.
    pub reasoning: Option<ReasoningEffort>,
}

/// Shared sink collecting `(serving model, usage)` of side provider calls.
///
/// Cloning shares the sink. Recording never fails: a poisoned lock is
/// recovered, since usage accounting must not fail the call it describes.
#[derive(Clone, Debug, Default)]
pub struct UsageCollector(Arc<std::sync::Mutex<Vec<(ModelRef, TokenUsage)>>>);

impl UsageCollector {
    /// Record one provider call's usage.
    pub fn record(&self, model: ModelRef, tokens: TokenUsage) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((model, tokens));
    }

    /// Drain every recorded call, oldest first.
    #[must_use]
    pub fn take(&self) -> Vec<(ModelRef, TokenUsage)> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// Drain a side-call stream into its text and the usage it reported.
///
/// Usage is returned even when the stream fails after reporting it, so a
/// billed call is never dropped from accounting.
pub(crate) async fn collect_text_and_usage(
    mut stream: EventStream,
) -> (Result<String, ProviderError>, Option<TokenUsage>) {
    let mut text = String::new();
    let mut usage: Option<TokenUsage> = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(Event::TextDelta { delta, .. }) => text.push_str(&delta),
            Ok(Event::MessageFinished {
                tokens: Some(tokens),
                ..
            }) => usage.get_or_insert_with(TokenUsage::default).merge(tokens),
            Ok(_) => {}
            Err(error) => return (Err(error), usage),
        }
    }
    (Ok(text), usage)
}
