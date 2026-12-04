//! Tool hook declarations shared by bundle preparation, plugin loading and the host.

use serde::{
    Deserialize,
    de::value::{Error, StrDeserializer},
};

use super::effects::EffectClass;

/// Whether the host awaits a tool hook's outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    /// Deliver telemetry asynchronously.
    Observe,
    /// Await the hook and apply its outcome.
    #[default]
    Intercept,
}

/// Compiled conjunction of tool name, effect, and metadata selectors.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HookMatcher {
    tools: Vec<String>,
    effect: Option<EffectClass>,
    notices: Option<bool>,
}

impl HookMatcher {
    /// Parse a name glob or set (`read|grep`), optionally joined with
    /// `effect == read_only` or `notices == true` using `&&`.
    pub fn parse(expression: &str, after: bool) -> Result<Self, &'static str> {
        let mut matcher = Self::default();
        let mut has_tools = false;
        for clause in expression.split("&&").map(str::trim) {
            if let Some((key, value)) = clause.split_once("==") {
                match key.trim() {
                    "effect" if matcher.effect.is_none() => {
                        matcher.effect = Some(
                            EffectClass::deserialize(StrDeserializer::<Error>::new(value.trim()))
                                .map_err(|_| "unknown hook effect class")?,
                        );
                    }
                    "notices" if after && matcher.notices.is_none() => {
                        matcher.notices = Some(match value.trim() {
                            "true" => true,
                            "false" => false,
                            _ => return Err("notices must equal true or false"),
                        });
                    }
                    _ => return Err("unsupported or repeated hook matcher predicate"),
                }
            } else if !has_tools {
                has_tools = true;
                for tool in clause.split('|').map(str::trim) {
                    if tool.is_empty()
                        || !tool
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-.*:/".contains(&b))
                    {
                        return Err("invalid tool name or glob in hook matcher");
                    }
                    matcher.tools.push(tool.to_owned());
                }
                matcher.tools.sort_unstable();
                matcher.tools.dedup();
                if matcher.tools.iter().any(|tool| tool == "*") {
                    matcher.tools.clear();
                }
            } else {
                return Err("hook matcher accepts one tool name set");
            }
        }
        Ok(matcher)
    }

    /// Test the selectors known before the body completes.
    pub fn matches_tool(&self, tool: &str, effect: Option<EffectClass>) -> bool {
        self.effect.is_none_or(|expected| Some(expected) == effect) && self.matches_name(tool)
    }

    /// Match the name independently of the call's effect.
    pub fn matches_name(&self, tool: &str) -> bool {
        self.tools.is_empty() || self.tools.iter().any(|pattern| glob_match(pattern, tool))
    }

    /// Whether before dispatch needs an effect classification.
    pub fn uses_effect(&self) -> bool {
        self.effect.is_some()
    }

    /// Whether dispatch needs the committed round's notice state.
    pub fn uses_notices(&self) -> bool {
        self.notices.is_some()
    }

    /// Test after-hook metadata.
    pub fn matches_notices(&self, notices: bool) -> bool {
        self.notices.is_none_or(|expected| expected == notices)
    }
}

/// `*` wildcard match (two-pointer, greedy backtrack). Used for permission
/// resource patterns like `git *`, `/tmp/*`, `*.rs`.
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}
