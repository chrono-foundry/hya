//! Session permission modes: the per-session-tree switch between asking the
//! user (`manual`), bypassing every permission check (`yolo`), and letting a
//! bundle-declared approver answer asks first (`<bundle-id>/<mode-id>`).
//!
//! The mode is event-sourced on the lineage root
//! ([`hya_native_v3_wire::domain::Event::SessionPermissionModeSet`]) and folded into
//! `SessionProjection.permission_mode`; descendants inherit the root's mode.
//! The engine folds these events into the live mode of each session's policy.
//! Subsequent checks see the switch through the session's [`PermissionPlane`].

use std::sync::Arc;

use crate::tool::{
    Action, Decision, PermissionInterceptor, PermissionModel, PermissionPlane, Resource,
};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{AgentName, SessionId};
use sha2::{Digest, Sha256};

use crate::engine::hooks::{HookChain, NativePermissionApproveInput};

/// Wire name of the built-in mode that sends asks to the user.
pub const MANUAL: &str = "manual";
/// Wire name of the built-in mode that bypasses every permission check.
pub const YOLO: &str = "yolo";
/// `source` of the built-in modes in [`PublishedPermissionMode`].
pub(crate) const BUILTIN_SOURCE: &str = "builtin";

/// A parsed session permission mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionPermissionMode {
    /// Asks go to the user (the process policy, with `danger` lowered to
    /// `default`).
    Manual,
    /// Every check is allowed immediately, including explicit deny rules
    /// (the `danger` invocation model, same as `--yolo`).
    Yolo,
    /// An explicit mode from the unified permission policy.
    Policy(PermissionModel),
    /// Manual policy plus the declaring bundle's `permission.approve` hook,
    /// consulted after every `permission.ask` interceptor deferred.
    Bundle {
        /// Declaring bundle id.
        bundle: String,
        /// Bundle-local mode id.
        mode: String,
    },
}

impl SessionPermissionMode {
    /// Parse a built-in policy mode, compatibility name, or `<bundle-id>/<mode-id>`.
    ///
    /// A bundle mode splits at the last `/`; both parts must be non-empty
    /// and the bundle id must itself contain a `/` (bundle ids are
    /// `<publisher>/<name>`). Availability is checked separately.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            MANUAL => Some(Self::Manual),
            YOLO => Some(Self::Yolo),
            "default" => Some(Self::Policy(PermissionModel::Default)),
            "accept_edits" => Some(Self::Policy(PermissionModel::AcceptEdits)),
            "plan" => Some(Self::Policy(PermissionModel::Plan)),
            "dont_ask" => Some(Self::Policy(PermissionModel::DontAsk)),
            "bypass" => Some(Self::Policy(PermissionModel::Bypass)),
            _ => {
                let (bundle, mode) = text.rsplit_once('/')?;
                (!mode.is_empty() && bundle.contains('/') && !bundle.starts_with('/')).then(|| {
                    Self::Bundle {
                        bundle: bundle.to_string(),
                        mode: mode.to_string(),
                    }
                })
            }
        }
    }

    /// Stable wire ID of this mode.
    #[must_use]
    pub(crate) fn as_wire(&self) -> String {
        match self {
            Self::Manual => MANUAL.to_string(),
            Self::Yolo => YOLO.to_string(),
            Self::Policy(model) => model.as_str().to_owned(),
            Self::Bundle { bundle, mode } => format!("{bundle}/{mode}"),
        }
    }

    /// Wire mode corresponding to the policy inherited by the session tree.
    #[must_use]
    pub(crate) fn process_default(process_model: Option<PermissionModel>) -> Self {
        match process_model {
            Some(PermissionModel::Danger) => Self::Yolo,
            Some(PermissionModel::Allow | PermissionModel::Strict) | None => Self::Manual,
            Some(model) => Self::Policy(model),
        }
    }
}

/// One permission mode declared by a runtime source (a bundle's
/// `permission_modes:` entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimePermissionMode {
    /// Bundle-local mode id.
    pub id: String,
    /// Short human-readable name.
    pub title: String,
    /// Longer description (may be empty).
    pub description: String,
}

/// One selectable mode as listed by `ListPermissionModes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedPermissionMode {
    /// Full mode id accepted by `UpdateSession` (`manual`, `yolo`, or
    /// `<bundle-id>/<mode-id>`).
    pub id: String,
    /// Short human-readable name.
    pub title: String,
    /// Longer description (may be empty).
    pub description: String,
    /// `builtin` or the declaring bundle id.
    pub source: String,
}

/// The built-in modes, with the compatibility names first.
#[must_use]
pub fn builtin_permission_modes() -> Vec<PublishedPermissionMode> {
    let mut modes = vec![
        PublishedPermissionMode {
            id: MANUAL.to_string(),
            title: "Manual".to_string(),
            description: "Ask the user before actions that need permission.".to_string(),
            source: BUILTIN_SOURCE.to_string(),
        },
        PublishedPermissionMode {
            id: YOLO.to_string(),
            title: "Yolo".to_string(),
            description: "Allow every action without asking, including explicitly denied ones."
                .to_string(),
            source: BUILTIN_SOURCE.to_string(),
        },
    ];
    modes.extend(
        [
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
        .map(|(id, title, description)| PublishedPermissionMode {
            id: id.into(),
            title: title.into(),
            description: description.into(),
            source: BUILTIN_SOURCE.into(),
        }),
    );
    modes
}

/// Derive one tool call's plane from the process plane and the mode.
///
/// `yolo` → the `danger` invocation model on this plane only. `manual` and
/// bundle modes → the process policy with a process-level bypass lowered
/// to `default`, so asks really reach the user (or approver). `approver`
/// (bundle modes only) is appended after the existing interceptors. The
/// process plane itself is never mutated: rules, grants, and the ask channel
/// stay shared.
#[must_use]
pub(crate) fn derive_plane(
    process: &PermissionPlane,
    mode: &SessionPermissionMode,
    approver: Option<Arc<dyn PermissionInterceptor>>,
) -> PermissionPlane {
    match mode {
        SessionPermissionMode::Yolo => {
            let model = if process.has_policy() {
                PermissionModel::Bypass
            } else {
                PermissionModel::Danger
            };
            process.with_invocation_model(model)
        }
        SessionPermissionMode::Policy(model) => process.with_invocation_model(*model),
        SessionPermissionMode::Manual | SessionPermissionMode::Bundle { .. } => {
            let plane = if matches!(
                process.invocation_model(),
                Some(PermissionModel::Danger | PermissionModel::Bypass)
            ) {
                process.with_invocation_model(PermissionModel::Default)
            } else {
                process.clone()
            };
            match approver {
                Some(approver) => plane.append_interceptor(approver),
                None => plane,
            }
        }
    }
}

/// Interceptor that forwards an ask to the declaring bundle's
/// `permission.approve` hook; `None` (defer, failure) falls through to the
/// user ask.
pub(crate) struct ModeApprover {
    hooks: Arc<HookChain>,
    root_session: SessionId,
    agent: Option<AgentName>,
    bundle: String,
    mode: String,
}

impl ModeApprover {
    pub(crate) fn new(
        hooks: Arc<HookChain>,
        root_session: SessionId,
        agent: Option<AgentName>,
        bundle: String,
        mode: String,
    ) -> Self {
        Self {
            hooks,
            root_session,
            agent,
            bundle,
            mode,
        }
    }
}

const MODE_APPROVER_IDENTITY_DOMAIN_V1: &[u8] = b"hya.permission.mode-approver/v1";

impl PermissionInterceptor for ModeApprover {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut bytes = MODE_APPROVER_IDENTITY_DOMAIN_V1.to_vec();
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
                    session: session.unwrap_or(self.root_session),
                    root_session: self.root_session,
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
    fn parse_and_wire_round_trip() {
        assert_eq!(
            SessionPermissionMode::parse("manual"),
            Some(SessionPermissionMode::Manual)
        );
        assert_eq!(
            SessionPermissionMode::parse("yolo"),
            Some(SessionPermissionMode::Yolo)
        );
        let bundle = SessionPermissionMode::parse("acme/approver/careful");
        assert_eq!(
            bundle,
            Some(SessionPermissionMode::Bundle {
                bundle: "acme/approver".to_string(),
                mode: "careful".to_string()
            })
        );
        assert_eq!(
            bundle.map(|mode| mode.as_wire()).as_deref(),
            Some("acme/approver/careful")
        );
        for invalid in ["", "danger", "careful", "acme/", "acme/approver/", "/x/y"] {
            assert_eq!(SessionPermissionMode::parse(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn process_default_follows_the_process_model() {
        assert_eq!(
            SessionPermissionMode::process_default(Some(PermissionModel::Danger)),
            SessionPermissionMode::Yolo
        );
        for model in [
            None,
            Some(PermissionModel::Allow),
            Some(PermissionModel::Strict),
        ] {
            assert_eq!(
                SessionPermissionMode::process_default(model),
                SessionPermissionMode::Manual
            );
        }
        for model in [
            PermissionModel::Default,
            PermissionModel::AcceptEdits,
            PermissionModel::Plan,
            PermissionModel::DontAsk,
            PermissionModel::Bypass,
        ] {
            assert_eq!(
                SessionPermissionMode::process_default(Some(model)),
                SessionPermissionMode::Policy(model)
            );
        }
    }

    #[test]
    fn derived_planes_never_touch_the_process_plane() {
        let policy = crate::tool::InvocationPolicy::default().with_model(PermissionModel::Danger);
        let (process, _asks) =
            PermissionPlane::new_with_policy(crate::tool::PermissionRules::default(), policy);
        let manual = derive_plane(&process, &SessionPermissionMode::Manual, None);
        assert_eq!(manual.invocation_model(), Some(PermissionModel::Default));
        assert_eq!(process.invocation_model(), Some(PermissionModel::Danger));

        let (strict, _asks) = PermissionPlane::new_with_policy(
            crate::tool::PermissionRules::default(),
            crate::tool::InvocationPolicy::default().with_model(PermissionModel::Strict),
        );
        let yolo = derive_plane(&strict, &SessionPermissionMode::Yolo, None);
        assert_eq!(yolo.invocation_model(), Some(PermissionModel::Danger));
        assert_eq!(strict.invocation_model(), Some(PermissionModel::Strict));
        let manual = derive_plane(&strict, &SessionPermissionMode::Manual, None);
        assert_eq!(manual.invocation_model(), Some(PermissionModel::Strict));
    }

    #[test]
    fn yolo_with_policy_maps_to_bypass_and_honors_deny_rules() {
        let deny_policy = crate::tool::PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
            default_mode: PermissionModel::Default,
            bypass_ignores_deny: false,
            deny: vec!["Bash(rm -rf *)".into()],
            ..crate::tool::PermissionRuleSpec::default()
        })
        .unwrap_or_else(|error| panic!("compile policy: {error}"));
        let (base, _asks) = PermissionPlane::new(crate::tool::PermissionRules::default());
        let plane = base.with_policy(deny_policy);

        let yolo = derive_plane(&plane, &SessionPermissionMode::Yolo, None);
        assert_eq!(yolo.invocation_model(), Some(PermissionModel::Bypass));
        assert_eq!(
            yolo.evaluate_invocation(&crate::tool::Invocation::command("bash", "rm -rf /"))
                .mode,
            crate::tool::Mode::Deny
        );
        assert_eq!(
            yolo.evaluate_invocation(&crate::tool::Invocation::command("bash", "git status"))
                .mode,
            crate::tool::Mode::Allow
        );

        let ignore_deny_policy =
            crate::tool::PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
                default_mode: PermissionModel::Default,
                bypass_ignores_deny: true,
                deny: vec!["Bash(rm -rf *)".into()],
                ..crate::tool::PermissionRuleSpec::default()
            })
            .unwrap_or_else(|error| panic!("compile policy: {error}"));
        let plane = base.with_policy(ignore_deny_policy);
        let yolo = derive_plane(&plane, &SessionPermissionMode::Yolo, None);
        assert_eq!(yolo.invocation_model(), Some(PermissionModel::Bypass));
        assert_eq!(
            yolo.evaluate_invocation(&crate::tool::Invocation::command("bash", "rm -rf /"))
                .mode,
            crate::tool::Mode::Allow
        );
    }
}
