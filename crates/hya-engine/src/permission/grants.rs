//! Saved and granted permissions, and which requests they cover.
use crate::tool::permission::{Action, ExactSubject, Mode, PermissionTarget, Resource, glob_match};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationDecision {
    pub mode: Mode,
    pub subject: ExactSubject,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub action: Action,
    pub resource_pattern: String,
    pub mode: Mode,
}

#[derive(Clone, Debug, Default)]
pub struct PermissionRules {
    pub rules: Vec<Rule>,
}

impl Rule {
    pub fn new(action: Action, resource_pattern: impl Into<String>, mode: Mode) -> Self {
        Self {
            action,
            resource_pattern: resource_pattern.into(),
            mode,
        }
    }
}

impl PermissionRules {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }
    pub(crate) fn matching_grant(&self, a: &Action, r: &Resource) -> Option<&Rule> {
        let t = r.pattern();
        self.rules.iter().find(|x| {
            &x.action == a
                && x.mode == Mode::Allow
                && if *a == Action::ExternalDirectory {
                    external_directory_grant_matches(&x.resource_pattern, &t)
                } else {
                    glob_match(&x.resource_pattern, &t)
                }
        })
    }
}

pub fn external_directory_grant_matches(p: &str, t: &str) -> bool {
    p == "*" || grant_directory(p) == grant_directory(t)
}

pub(crate) fn grant_directory(p: &str) -> &str {
    match p.strip_suffix("/*") {
        Some("") => "/",
        Some(d) => d,
        None => p,
    }
}

pub(crate) fn saved_subject(a: &Action, pat: &str) -> Option<ExactSubject> {
    if pat == "*" {
        return None;
    }
    let t = match a {
        Action::Tool => PermissionTarget::Tool,
        Action::Mcp => PermissionTarget::Mcp,
        Action::Bash => PermissionTarget::Command,
        _ => return None,
    };
    Some(ExactSubject::new(t, pat))
}
