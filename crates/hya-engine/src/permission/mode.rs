//! The permission mode of a session, applied to the process rules.
use std::sync::Arc;

use futures::future::BoxFuture;
use hya_bus_host::{HookChain, hooks::NativePermissionApproveInput};
use hya_domain::domain::{AgentName, SessionId};
use sha2::{Digest, Sha256};

use super::PermissionPlane;
use crate::tool::{
    Action, Decision, PermissionInterceptor, PermissionModel, PermissionToolCall, Resource,
    SessionPermissionMode,
};

/// The built-in model a session runs on. A bundle mode keeps the process
/// model, except that `bypass` and `dont_ask`, which answer every ask
/// themselves, drop to `default` so those asks reach the bundle approver.
pub fn effective_model(
    process: PermissionModel,
    mode: Option<&SessionPermissionMode>,
) -> PermissionModel {
    match mode {
        Some(SessionPermissionMode::Builtin(m)) => *m,
        Some(SessionPermissionMode::Bundle { .. })
            if matches!(process, PermissionModel::Bypass | PermissionModel::DontAsk) =>
        {
            PermissionModel::Default
        }
        Some(SessionPermissionMode::Bundle { .. }) | None => process,
    }
}

/// Apply a session mode to a process plane.
pub fn derive_plane(
    process: &PermissionPlane,
    mode: &SessionPermissionMode,
    approver: Option<Arc<dyn PermissionInterceptor>>,
) -> PermissionPlane {
    let p = process.with_invocation_model(effective_model(process.invocation_model(), Some(mode)));
    approver.map_or(p.clone(), |a| p.append_interceptor(a))
}

pub struct ModeApprover {
    hooks: Arc<HookChain>,
    root: SessionId,
    agent: Option<AgentName>,
    bundle: String,
    mode: String,
}

impl ModeApprover {
    pub fn new(
        hooks: Arc<HookChain>,
        root: SessionId,
        agent: Option<AgentName>,
        bundle: String,
        mode: String,
    ) -> Self {
        Self {
            hooks,
            root,
            agent,
            bundle,
            mode,
        }
    }
}

impl PermissionInterceptor for ModeApprover {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut bytes = b"hya.permission.mode-approver/v1".to_vec();
        for part in [self.bundle.as_bytes(), self.mode.as_bytes()] {
            bytes.extend_from_slice(&u64::try_from(part.len()).ok()?.to_be_bytes());
            bytes.extend_from_slice(part);
        }
        Some(Sha256::digest(bytes).into())
    }
    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            self.hooks
                .permission_approve(NativePermissionApproveInput {
                    session: session.unwrap_or(self.root),
                    root_session: self.root,
                    agent: self.agent.clone(),
                    mode: self.mode.clone(),
                    action,
                    resource: resource.clone(),
                    tool_call: call.cloned(),
                })
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{PermissionPolicy, PermissionRuleSpec};
    use crate::tool::{Invocation, Mode};

    #[test]
    fn derived_modes_follow_the_session_and_bypass_honors_denies() {
        let (base, _) = PermissionPlane::new(PermissionPolicy::default());
        let bypass = base.with_invocation_model(PermissionModel::Bypass);
        for m in PermissionModel::ALL {
            let mode = SessionPermissionMode::Builtin(m);
            assert_eq!(derive_plane(&bypass, &mode, None).invocation_model(), m);
        }
        let bundle = SessionPermissionMode::parse("acme/approver/careful")
            .unwrap_or_else(|| unreachable!("valid bundle mode"));
        for (process, expected) in [
            (PermissionModel::Default, PermissionModel::Default),
            (PermissionModel::AcceptEdits, PermissionModel::AcceptEdits),
            (PermissionModel::Plan, PermissionModel::Plan),
            (PermissionModel::DontAsk, PermissionModel::Default),
            (PermissionModel::Bypass, PermissionModel::Default),
        ] {
            let p = base.with_invocation_model(process);
            assert_eq!(
                derive_plane(&p, &bundle, None).invocation_model(),
                expected,
                "{process:?}"
            );
        }
        for (ignore_deny, expected_rm) in [(false, Mode::Deny), (true, Mode::Allow)] {
            let policy = PermissionPolicy::compile(PermissionRuleSpec {
                bypass_ignores_deny: ignore_deny,
                deny: vec!["Bash(rm -rf *)".into()],
                ..Default::default()
            })
            .unwrap_or_else(|e| panic!("compile policy: {e}"));
            let p = derive_plane(
                &base.with_policy(policy),
                &SessionPermissionMode::Builtin(PermissionModel::Bypass),
                None,
            );
            assert_eq!(p.invocation_model(), PermissionModel::Bypass);
            assert_eq!(
                p.evaluate_invocation(&Invocation::command("bash", "rm -rf /"))
                    .mode,
                expected_rm
            );
            assert_eq!(
                p.evaluate_invocation(&Invocation::command("bash", "git status"))
                    .mode,
                Mode::Allow
            );
        }
    }
}
