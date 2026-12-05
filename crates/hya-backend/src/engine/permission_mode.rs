use crate::engine::hooks::{HookChain, NativePermissionApproveInput};
use crate::tool::{
    Action, Decision, PermissionInterceptor, PermissionModel, PermissionPlane, Resource,
};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{AgentName, SessionId};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const MANUAL: &str = "manual";
pub const YOLO: &str = "yolo";
pub(crate) const BUILTIN_SOURCE: &str = "builtin";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionPermissionMode {
    Manual,
    Yolo,
    Policy(PermissionModel),
    Bundle { bundle: String, mode: String },
}

impl SessionPermissionMode {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            MANUAL => Self::Manual,
            YOLO => Self::Yolo,
            "default" => Self::Policy(PermissionModel::Default),
            "accept_edits" => Self::Policy(PermissionModel::AcceptEdits),
            "plan" => Self::Policy(PermissionModel::Plan),
            "dont_ask" => Self::Policy(PermissionModel::DontAsk),
            "bypass" => Self::Policy(PermissionModel::Bypass),
            _ => {
                let (b, m) = text.rsplit_once('/')?;
                if m.is_empty() || !b.contains('/') || b.starts_with('/') {
                    return None;
                }
                Self::Bundle {
                    bundle: b.into(),
                    mode: m.into(),
                }
            }
        })
    }
    pub(crate) fn as_wire(&self) -> String {
        match self {
            Self::Manual => MANUAL.into(),
            Self::Yolo => YOLO.into(),
            Self::Policy(m) => m.as_str().into(),
            Self::Bundle { bundle, mode } => format!("{bundle}/{mode}"),
        }
    }
    pub(crate) fn process_default(model: Option<PermissionModel>) -> Self {
        match model {
            Some(PermissionModel::Danger) => Self::Yolo,
            Some(PermissionModel::Allow | PermissionModel::Strict) | None => Self::Manual,
            Some(m) => Self::Policy(m),
        }
    }
}

macro_rules! mode_dto {
    ($(pub struct $n:ident { $(pub $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Clone, Debug, PartialEq, Eq)] pub struct $n { $(pub $f: $t),* })*
    };
}
mode_dto! {
    pub struct RuntimePermissionMode { pub id: String, pub title: String, pub description: String }
    pub struct PublishedPermissionMode { pub id: String, pub title: String, pub description: String, pub source: String }
}

pub fn builtin_permission_modes() -> Vec<PublishedPermissionMode> {
    [
        (
            MANUAL,
            "Manual",
            "Ask the user before actions that need permission.",
        ),
        (
            YOLO,
            "Yolo",
            "Allow every action without asking, including explicitly denied ones.",
        ),
        (
            "default",
            "Default",
            "Ask before actions that need permission.",
        ),
        (
            "accept_edits",
            "Accept edits",
            "Also allow workspace edits and writes.",
        ),
        (
            "plan",
            "Plan",
            "Allow read-only analysis and ask before mutations.",
        ),
        (
            "dont_ask",
            "Don't ask",
            "Reject actions that would require approval.",
        ),
        (
            "bypass",
            "Bypass",
            "Skip prompts while honoring explicit denies by default.",
        ),
    ]
    .into_iter()
    .map(|(id, t, d)| PublishedPermissionMode {
        id: id.into(),
        title: t.into(),
        description: d.into(),
        source: BUILTIN_SOURCE.into(),
    })
    .collect()
}

pub(crate) fn derive_plane(
    process: &PermissionPlane,
    mode: &SessionPermissionMode,
    approver: Option<Arc<dyn PermissionInterceptor>>,
) -> PermissionPlane {
    match mode {
        SessionPermissionMode::Yolo => process.with_invocation_model(if process.has_policy() {
            PermissionModel::Bypass
        } else {
            PermissionModel::Danger
        }),
        SessionPermissionMode::Policy(m) => process.with_invocation_model(*m),
        SessionPermissionMode::Manual | SessionPermissionMode::Bundle { .. } => {
            let p = if matches!(
                process.invocation_model(),
                Some(PermissionModel::Danger | PermissionModel::Bypass)
            ) {
                process.with_invocation_model(PermissionModel::Default)
            } else {
                process.clone()
            };
            approver.map_or(p.clone(), |a| p.append_interceptor(a))
        }
    }
}

pub(crate) struct ModeApprover {
    hooks: Arc<HookChain>,
    root: SessionId,
    agent: Option<AgentName>,
    bundle: String,
    mode: String,
}
impl ModeApprover {
    pub(crate) fn new(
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
                })
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_mode_parse_default_and_plane_derivation() {
        assert_eq!(
            SessionPermissionMode::parse("manual"),
            Some(SessionPermissionMode::Manual)
        );
        assert_eq!(
            SessionPermissionMode::parse("yolo"),
            Some(SessionPermissionMode::Yolo)
        );
        let b = SessionPermissionMode::parse("acme/approver/careful");
        assert_eq!(
            b,
            Some(SessionPermissionMode::Bundle {
                bundle: "acme/approver".into(),
                mode: "careful".into()
            })
        );
        assert_eq!(
            b.map(|m| m.as_wire()).as_deref(),
            Some("acme/approver/careful")
        );
        for bad in ["", "danger", "careful", "acme/", "acme/approver/", "/x/y"] {
            assert_eq!(SessionPermissionMode::parse(bad), None, "{bad}");
        }
        assert_eq!(
            SessionPermissionMode::process_default(Some(PermissionModel::Danger)),
            SessionPermissionMode::Yolo
        );
        for m in [
            None,
            Some(PermissionModel::Allow),
            Some(PermissionModel::Strict),
        ] {
            assert_eq!(
                SessionPermissionMode::process_default(m),
                SessionPermissionMode::Manual
            );
        }
        for m in [
            PermissionModel::Default,
            PermissionModel::AcceptEdits,
            PermissionModel::Plan,
            PermissionModel::DontAsk,
            PermissionModel::Bypass,
        ] {
            assert_eq!(
                SessionPermissionMode::process_default(Some(m)),
                SessionPermissionMode::Policy(m)
            );
        }
        let (danger, _) = PermissionPlane::new_with_policy(
            Default::default(),
            crate::tool::InvocationPolicy::default().with_model(PermissionModel::Danger),
        );
        assert_eq!(
            (
                derive_plane(&danger, &SessionPermissionMode::Manual, None).invocation_model(),
                danger.invocation_model()
            ),
            (
                Some(PermissionModel::Default),
                Some(PermissionModel::Danger)
            )
        );
        let (strict, _) = PermissionPlane::new_with_policy(
            Default::default(),
            crate::tool::InvocationPolicy::default().with_model(PermissionModel::Strict),
        );
        assert_eq!(
            (
                derive_plane(&strict, &SessionPermissionMode::Yolo, None).invocation_model(),
                derive_plane(&strict, &SessionPermissionMode::Manual, None).invocation_model(),
                strict.invocation_model()
            ),
            (
                Some(PermissionModel::Danger),
                Some(PermissionModel::Strict),
                Some(PermissionModel::Strict)
            )
        );
        let (base, _) = PermissionPlane::new(Default::default());
        for (ignore_deny, expected_rm) in [
            (false, crate::tool::Mode::Deny),
            (true, crate::tool::Mode::Allow),
        ] {
            let policy = crate::tool::PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
                default_mode: PermissionModel::Default,
                bypass_ignores_deny: ignore_deny,
                deny: vec!["Bash(rm -rf *)".into()],
                ..Default::default()
            })
            .unwrap_or_else(|e| panic!("compile policy: {e}"));
            let yolo = derive_plane(
                &base.with_policy(policy),
                &SessionPermissionMode::Yolo,
                None,
            );
            assert_eq!(yolo.invocation_model(), Some(PermissionModel::Bypass));
            assert_eq!(
                yolo.evaluate_invocation(&crate::tool::Invocation::command("bash", "rm -rf /"))
                    .mode,
                expected_rm
            );
            assert_eq!(
                yolo.evaluate_invocation(&crate::tool::Invocation::command("bash", "git status"))
                    .mode,
                crate::tool::Mode::Allow
            );
        }
    }
}
