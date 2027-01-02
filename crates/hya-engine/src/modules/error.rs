use crate::tool::deadline;

/// Module failures never carry provider bodies, prompts or bundle diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ModuleError {
    #[error("module unavailable")]
    Unavailable,
    #[error("run time budget exhausted")]
    BudgetExhausted,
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
    pub max_output_bytes: usize,
    pub fallback: bool,
    pub revoked: tokio_util::sync::CancellationToken,
}

impl ModuleBinding {
    pub(crate) fn check(&self) -> Result<(), ModuleError> {
        if self.revoked.is_cancelled() {
            Err(ModuleError::Cancelled)
        } else if deadline::current().is_some_and(|run| run.remaining().is_zero()) {
            Err(ModuleError::BudgetExhausted)
        } else {
            Ok(())
        }
    }

    /// A decision may take as long as it needs. Only a revoked grant or the
    /// end of the run's own time budget stops one from outside.
    pub(crate) async fn interrupted(binding: Option<&Self>) -> ModuleError {
        let Some(binding) = binding else {
            return std::future::pending().await;
        };
        let run_ends = async {
            match deadline::current() {
                Some(run) => tokio::time::sleep(run.remaining()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = binding.revoked.cancelled() => ModuleError::Cancelled,
            () = run_ends => ModuleError::BudgetExhausted,
        }
    }

    pub(crate) fn may_fallback(&self, error: ModuleError) -> bool {
        self.fallback && error == ModuleError::ExecutionFailed && self.check().is_ok()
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
    async fn only_revocation_or_the_run_budget_interrupts_a_decision() {
        let binding = ModuleBinding {
            provider: "test/peer".into(),
            max_output_bytes: 1024,
            fallback: true,
            revoked: Default::default(),
        };
        let day = Duration::from_secs(86_400);
        let wait = tokio::time::timeout(day, ModuleBinding::interrupted(Some(&binding)));
        assert!(wait.await.is_err());
        assert!(binding.may_fallback(ModuleError::ExecutionFailed));
        assert!(!binding.may_fallback(ModuleError::InvalidDecision));

        let run = deadline::RunContext::new(Some(Duration::from_secs(5)));
        run.scope(async {
            assert!(binding.may_fallback(ModuleError::ExecutionFailed));
            let error = ModuleBinding::interrupted(Some(&binding)).await;
            assert_eq!(error, ModuleError::BudgetExhausted);
            assert!(!binding.may_fallback(ModuleError::ExecutionFailed));
        })
        .await;

        binding.revoked.cancel();
        let error = ModuleBinding::interrupted(Some(&binding)).await;
        assert_eq!(error, ModuleError::Cancelled);
        assert!(!binding.may_fallback(ModuleError::ExecutionFailed));
    }
}
