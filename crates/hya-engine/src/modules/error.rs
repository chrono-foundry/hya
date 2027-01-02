/// Module failures never carry provider bodies, prompts or bundle diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ModuleError {
    #[error("module unavailable")]
    Unavailable,
    #[error("module deadline exceeded")]
    Timeout,
    #[error("module cancelled")]
    Cancelled,
    #[error("incompatible module")]
    Incompatible,
    #[error(
        "module request or reply exceeds unary capacity and the provider has no matching stream"
    )]
    StreamRequired,
    #[error("invalid module decision")]
    InvalidDecision,
    #[error("module execution failed")]
    ExecutionFailed,
}

/// The host retains the grant independently of the replaceable implementation.
/// A selection change does not revoke a grant.
pub struct ModuleBinding {
    pub provider: String,
    pub timeout: std::time::Duration,
    pub max_output_bytes: usize,
    pub fallback: bool,
    pub revoked: tokio_util::sync::CancellationToken,
}

/// One budget across all exchanges in a single module decision.
#[derive(Clone, Copy)]
pub(crate) struct ModuleCall<'a> {
    pub binding: &'a ModuleBinding,
    pub deadline: tokio::time::Instant,
}

impl ModuleCall<'_> {
    pub fn check(self) -> Result<(), ModuleError> {
        if self.binding.revoked.is_cancelled() {
            Err(ModuleError::Cancelled)
        } else if tokio::time::Instant::now() >= self.deadline {
            Err(ModuleError::Timeout)
        } else {
            Ok(())
        }
    }

    pub async fn interrupted(call: Option<Self>) -> ModuleError {
        let Some(call) = call else {
            return std::future::pending().await;
        };
        tokio::select! {
            biased;
            () = call.binding.revoked.cancelled() => ModuleError::Cancelled,
            () = tokio::time::sleep_until(call.deadline) => ModuleError::Timeout,
        }
    }
}

impl ModuleBinding {
    pub(crate) fn start(&self) -> ModuleCall<'_> {
        ModuleCall {
            binding: self,
            deadline: self.deadline(crate::tool::deadline::current().map(|d| d.remaining())),
        }
    }

    /// Compute once at the start of the logical operation, including any
    /// local recovery. Opening a stream or changing phases grants no extra time.
    pub fn deadline(&self, remaining: Option<std::time::Duration>) -> tokio::time::Instant {
        tokio::time::Instant::now() + remaining.map_or(self.timeout, |r| r.min(self.timeout))
    }

    pub(crate) fn may_fallback(&self, error: ModuleError, deadline: tokio::time::Instant) -> bool {
        self.fallback
            && error == ModuleError::ExecutionFailed
            && !self.revoked.is_cancelled()
            && tokio::time::Instant::now() < deadline
    }

    pub(crate) fn notice(
        &self,
        session: hya_domain::domain::SessionId,
        slot: &str,
        error: ModuleError,
        success: bool,
    ) -> hya_domain::domain::Event {
        hya_domain::domain::Event::Extension {
            session,
            bundle: "hya/engine".into(),
            kind: "module_fallback".into(),
            payload: serde_json::json!({
                "slot": slot,
                "provider": self.provider,
                "reason": error.to_string(),
                "success": success,
            }),
        }
    }
}

/// Render a host decision or adjustment for transcript clients.
pub fn engine_notice_summary(
    bundle: &str,
    kind: &str,
    payload: &serde_json::Value,
) -> Option<String> {
    if bundle != "hya/engine" {
        return None;
    }
    if kind == "effort_adjusted" {
        let text = |key: &str| payload.get(key)?.as_str();
        return Some(format!(
            "Child reasoning on {} changed from {} to {} ({}, {}).",
            text("model")?,
            text("requested_effort")?,
            text("effective_effort")?,
            text("limits")?,
            text("reason")?
        ));
    }
    if kind != "module_fallback" {
        return None;
    }
    let slot = payload.get("slot")?.as_str()?;
    let provider = payload.get("provider")?.as_str()?;
    let reason = payload.get("reason")?.as_str()?;
    let outcome = if payload.get("success")?.as_bool()? {
        "Hya used the built-in policy."
    } else {
        "The built-in policy also failed."
    };
    Some(format!(
        "{provider} failed to decide {slot} ({reason}). {outcome}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn recovery_consumes_the_original_slot_and_turn_budget() {
        let binding = ModuleBinding {
            provider: "test/peer".into(),
            timeout: Duration::from_secs(2),
            max_output_bytes: 1024,
            fallback: true,
            revoked: Default::default(),
        };
        let slot = binding.deadline(None);
        let turn = binding.deadline(Some(Duration::from_millis(600)));
        tokio::time::advance(Duration::from_millis(599)).await;
        assert!(binding.may_fallback(ModuleError::ExecutionFailed, turn));
        assert!(!binding.may_fallback(ModuleError::InvalidDecision, turn));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!binding.may_fallback(ModuleError::ExecutionFailed, turn));
        assert!(binding.may_fallback(ModuleError::ExecutionFailed, slot));
        tokio::time::advance(Duration::from_millis(1400)).await;
        assert!(!binding.may_fallback(ModuleError::ExecutionFailed, slot));
        binding.revoked.cancel();
        assert!(!binding.may_fallback(ModuleError::ExecutionFailed, binding.deadline(None)));
    }
}
