use super::error::{ModuleBinding, ModuleError};
use crate::provider::{ProviderError, ProviderRetryClass};
use futures::future::BoxFuture;
use std::time::Duration;

/// Choose the next delay for one eligible failure. The engine enforces limits
/// and owns the wait, cancellation, retry counter and notification.
pub trait RetryPolicy: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }

    fn decide<'a>(
        &'a self,
        input: &'a RetryInput,
    ) -> BoxFuture<'a, Result<RetryDecision, ModuleError>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryInput {
    pub failure: RetryFailure,
    /// Retries scheduled since the last collected round or steering boundary.
    pub retries_used: u32,
    pub max_retries: u32,
    pub suggested_delay: Duration,
    pub max_delay: Duration,
    /// Time to the final window. A wait must leave some of this time unused.
    pub remaining_budget: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryFailure {
    pub class: RetryFailureClass,
    pub phase: RetryPhase,
    pub http_status: Option<u16>,
    pub retry_after: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryFailureClass {
    Transient,
    InterruptedBody,
    TruncatedBody,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryPhase {
    BeforeStream,
    InStream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryDecision {
    Stop,
    RetryAfter { delay: Duration },
}

impl RetryFailure {
    pub(crate) fn classify(error: &ProviderError, started: bool) -> Option<Self> {
        let class = match error.retry_class() {
            ProviderRetryClass::Terminal => return None,
            ProviderRetryClass::Transient => RetryFailureClass::Transient,
            ProviderRetryClass::InterruptedBody => RetryFailureClass::InterruptedBody,
            ProviderRetryClass::TruncatedBody => RetryFailureClass::TruncatedBody,
        };
        Some(Self {
            class,
            phase: if started {
                RetryPhase::InStream
            } else {
                RetryPhase::BeforeStream
            },
            http_status: match error {
                ProviderError::HttpStatus { status, .. } => Some(*status),
                _ => None,
            },
            retry_after: error.retry_after(),
        })
    }
}

/// Keep the host's backoff schedule independent of transport-level retries.
pub struct BuiltinRetry;
impl RetryPolicy for BuiltinRetry {
    fn decide<'a>(
        &'a self,
        input: &'a RetryInput,
    ) -> BoxFuture<'a, Result<RetryDecision, ModuleError>> {
        Box::pin(async move {
            Ok(RetryDecision::RetryAfter {
                delay: input.suggested_delay,
            })
        })
    }
}

/// End the round on the first failure after provider and route handling.
pub struct NoRetry;
impl RetryPolicy for NoRetry {
    fn decide<'a>(
        &'a self,
        _: &'a RetryInput,
    ) -> BoxFuture<'a, Result<RetryDecision, ModuleError>> {
        Box::pin(async { Ok(RetryDecision::Stop) })
    }
}
