//! Authorize reasoning on the actual candidate. This is separate from the
//! provider's fallback chain (notably, minimal is never raised to low here).
use super::super::effort::EffortIntent;
use super::invocation::TurnContext;
use crate::core_kernel::{
    CoreError,
    kernel::effort_fallback::{EffortLimits, split_effort},
};
use crate::engine::EffortSource;
use crate::modules::{
    ModuleError, ReasoningDecision, ReasoningInput, ReasoningSource, ReasoningTarget,
};
use crate::provider::{ProviderError, ReasoningEffort as E, router::ResolvedRoute};
use hya_domain::domain::ModelRef;

const LEVELS: [E; 9] = [
    E::Off,
    E::Minimal,
    E::Low,
    E::Medium,
    E::High,
    E::XHigh,
    E::Max,
    E::Ultra,
    E::Persistent,
];

fn permits(limit: E, value: E) -> bool {
    if value == limit {
        return true;
    }
    if value == E::Off || limit == E::Off {
        return false;
    }
    match limit {
        E::Ultra | E::Persistent => !matches!(value, E::Ultra | E::Persistent),
        _ => LEVELS
            .iter()
            .take_while(|e| **e != limit)
            .any(|e| *e == value),
    }
}

pub(super) fn within(
    model: &ModelRef,
    route: &ResolvedRoute,
    limits: &EffortLimits,
    ceiling: E,
) -> Option<E> {
    LEVELS.iter().rev().copied().find(|&e| {
        permits(ceiling, e)
            && !limits.is_refused(model, e)
            && route.supports_reasoning_effort(model, e) == Some(true)
    })
}

#[derive(Clone, Copy)]
pub(super) struct Choice {
    pub approved: Option<E>,
    pub bounded: bool,
    pub used_policy: bool,
    pub intent: EffortIntent,
    pub adjusted: Option<Adjustment>,
}

#[derive(Clone, Copy)]
pub(super) struct Adjustment {
    pub requested: E,
    pub caps: [Option<E>; 4],
    pub clipped: bool,
}

impl Adjustment {
    pub(super) fn payload(self, model: &ModelRef, sent: E) -> serde_json::Value {
        let labels = ["agent", "model", "session", "candidate"];
        let mut caps = String::new();
        for (label, effort) in labels.into_iter().zip(self.caps) {
            if let Some(limit) = effort {
                if !caps.is_empty() {
                    caps.push_str(", ");
                }
                caps.push_str(label);
                caps.push('=');
                caps.push_str(limit.as_str());
            }
        }
        if caps.is_empty() {
            caps.push_str("no user limit");
        }
        serde_json::json!({
            "model":split_effort(model).0,
            "requested_effort":self.requested.as_str(),
            "limits":caps,
            "effective_effort":sent.as_str(),
            "reason":if self.clipped {"effort limit and available levels"} else {"model support or previous refusal"}
        })
    }
}

pub(super) struct Candidate<'a> {
    pub model: &'a ModelRef,
    pub route: &'a ResolvedRoute,
    pub agent: &'a str,
    pub initial: EffortIntent,
    pub intent: EffortIntent,
    pub limits: &'a EffortLimits,
    pub inherited: bool,
    pub fixed: Option<E>,
    pub explicit_off: bool,
}

impl Candidate<'_> {
    pub(super) async fn resolve(&self, tc: &TurnContext) -> Result<Choice, CoreError> {
        let Self {
            model,
            route,
            agent,
            initial,
            intent,
            limits,
            inherited,
            fixed,
            explicit_off,
        } = *self;
        // A fallback without its own suffix inherits the original request, never
        // the first candidate's policy decision or a provider downgrade.
        let local = !inherited
            || intent.protected
            || intent.user_model.is_some()
            || intent.user_agent.is_some();
        let default = if local { intent } else { initial };
        let mut choice = Choice {
            approved: fixed.or(default.selected.effort),
            bounded: false,
            used_policy: false,
            intent,
            adjusted: None,
        };
        let incompatible = |e: E| {
            ProviderError::Incompatible(format!(
                "no verifiable reasoning effort on {} within the requested limits ({})",
                split_effort(model).0,
                e.as_str()
            ))
        };
        if let Some(child) = tc.child {
            let pinned = tc
                .binding
                .session_agent_model(agent)
                .and_then(|m| split_effort(m).1);
            // A candidate's own suffix cannot lift the parent's ceiling.
            let suffix = if fixed.is_none() {
                split_effort(model).1
            } else {
                None
            };
            let caps = [intent.user_agent, intent.user_model, pinned, suffix];
            let request = fixed.or(child.requested).or(suffix);
            let limit = caps.iter().copied().flatten().next();
            if let Some(requested) = request
                .or(limit)
                .or(choice.approved.filter(|e| *e == E::Off))
            {
                let ceiling = if requested == E::Off || caps.contains(&Some(E::Off)) {
                    E::Off
                } else {
                    LEVELS
                        .iter()
                        .rev()
                        .copied()
                        .find(|&e| {
                            permits(requested, e)
                                && caps.iter().flatten().all(|&cap| permits(cap, e))
                        })
                        .ok_or_else(|| incompatible(requested))?
                };
                let approved =
                    within(model, route, limits, ceiling).ok_or_else(|| incompatible(ceiling))?;
                choice.approved = Some(approved);
                choice.bounded = true;
                choice.adjusted = (approved != requested).then_some(Adjustment {
                    requested,
                    caps,
                    clipped: ceiling != requested,
                });
                return Ok(choice);
            }
        }
        if choice.approved == Some(E::Off)
            && (explicit_off
                || fixed.is_some()
                || tc.modules.reasoning.is_some()
                || intent.user_agent == Some(E::Off)
                || intent.user_model == Some(E::Off))
        {
            within(model, route, limits, E::Off).ok_or_else(|| incompatible(E::Off))?;
            choice.bounded = true;
            return Ok(choice);
        }
        let Some(policy) = tc.modules.reasoning.as_deref().filter(|_| {
            fixed.is_none()
                && !default.protected
                && intent.user_agent.is_none()
                && intent.user_model.is_none()
        }) else {
            return Ok(choice);
        };
        let source = if !local {
            ReasoningSource::InheritedRequest
        } else {
            match default.selected.source {
                EffortSource::ModelDefault => ReasoningSource::ModelDefault,
                EffortSource::GlobalDefault => ReasoningSource::GlobalDefault,
                EffortSource::Agent => ReasoningSource::AgentDefault,
                EffortSource::None => ReasoningSource::NoDefault,
                EffortSource::Suffix | EffortSource::Preference => return Ok(choice),
            }
        };
        let (mut supported, mut unknown, mut refused, mut allowed) =
            ([E::Off; 9], [E::Off; 9], [E::Off; 9], [E::Off; 9]);
        let (mut ns, mut nu, mut nr, mut na) = (0, 0, 0, 0);
        for e in LEVELS {
            let support = route.supports_reasoning_effort(model, e);
            match support {
                Some(true) => {
                    supported[ns] = e;
                    ns += 1;
                }
                None => {
                    unknown[nu] = e;
                    nu += 1;
                }
                Some(false) => {}
            }
            if limits.is_refused(model, e) {
                refused[nr] = e;
                nr += 1;
            } else if support == Some(true) || (support.is_none() && e != E::Off) {
                allowed[na] = e;
                na += 1;
            }
        }
        // Omission is always available on this unbounded default path.
        if na == 0 {
            return Ok(choice);
        }
        let base = split_effort(model).0;
        let (provider_id, model_id) = base.split_once('/').unwrap_or((route.provider_id(), base));
        let input = ReasoningInput {
            provider_id,
            model_id,
            agent_id: agent,
            target: if tc.child.is_some() {
                ReasoningTarget::ChildAgent
            } else {
                ReasoningTarget::PrimaryAgent
            },
            source,
            suggested_effort: choice.approved,
            supported: &supported[..ns],
            unknown_support: &unknown[..nu],
            refused: &refused[..nr],
            allowed: &allowed[..na],
            allow_omit: true,
        };
        let decision = tc
            .decide(
                "reasoning",
                policy.binding(),
                async { policy.resolve(&input).await.map(Some) },
                || None,
            )
            .await?;
        choice.used_policy = true;
        match decision {
            None => {}
            Some(ReasoningDecision::Omit) => choice.approved = None,
            Some(ReasoningDecision::Use(e)) if input.allowed.contains(&e) => {
                choice.approved = Some(e);
                choice.bounded = e == E::Off;
            }
            _ => {
                return Err(CoreError::Invalid(format!(
                    "reasoning policy: {}",
                    ModuleError::InvalidDecision
                )));
            }
        }
        Ok(choice)
    }
}
