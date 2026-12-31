//! What a tool tells the kernel about its calls, so that nothing has to know
//! the tool by its name.
use super::{Action, Resource, hook_matcher::glob_match};
use serde::Deserialize;
use serde_json::Value;

/// What a tool tells the kernel about its calls.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolContract {
    /// The resource that a call works on.
    pub target: Option<ToolTarget>,
    /// Whether it takes URIs of the registered schemes for a file.
    pub uri: Option<UriAccess>,
    /// Glob patterns of the only models that get the tool, if limited.
    pub models: Option<Vec<String>>,
    /// `metadata.display.groups` of a result lists the files it read.
    pub reports_matches: bool,
    /// A call with `op: "input"` types its `text` into the terminal of a job.
    /// Only a built-in tool can do that, so no descriptor declares it.
    #[serde(skip)]
    pub terminal_input: bool,
}

/// What a tool does with the URIs of the registered schemes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum UriAccess {
    /// It reads them.
    Read,
    /// It writes them.
    Write,
}

/// The resource that a call works on.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolTarget {
    /// Where the arguments name the resource.
    pub source: TargetSource,
    /// Without one the call reads a file, or changes those of a patch, but no
    /// permission rule covers it.
    pub action: Option<TargetAction>,
}

/// Where the arguments name the resource.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TargetSource {
    /// The arguments that may name the resource, the preferred one first.
    Fields(Vec<String>),
    /// The files that the patch text in the arguments names.
    Patch,
}

/// What a call does with its target.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TargetAction {
    /// Reads a file.
    Read,
    /// Searches the content of files.
    Grep,
    /// Searches for files by name.
    Glob,
    /// Changes a file.
    Edit,
    /// Creates or replaces a file.
    Write,
    /// Loads a skill.
    Skill,
    /// Fetches a URL.
    WebFetch,
    /// Searches the web.
    WebSearch,
}

impl TargetAction {
    /// The permission action.
    #[must_use]
    pub fn action(self) -> Action {
        match self {
            Self::Read => Action::Read,
            Self::Grep => Action::Grep,
            Self::Glob => Action::Glob,
            Self::Edit => Action::Edit,
            Self::Write => Action::custom("write"),
            Self::Skill => Action::Skill,
            Self::WebFetch => Action::WebFetch,
            Self::WebSearch => Action::WebSearch,
        }
    }
    /// The permission resource that `value` names.
    #[must_use]
    pub fn resource(self, value: String) -> Resource {
        match self {
            Self::Read | Self::Grep | Self::Glob | Self::Edit | Self::Write => {
                Resource::Path(value)
            }
            Self::Skill => Resource::Skill(value),
            Self::WebFetch => Resource::Url(value),
            Self::WebSearch => Resource::WebSearch(value),
        }
    }
}

impl ToolTarget {
    /// A target that one of `fields` names.
    #[must_use]
    pub fn fields<const N: usize>(fields: [&str; N], action: Option<TargetAction>) -> Self {
        Self {
            source: TargetSource::Fields(fields.map(str::to_owned).into()),
            action,
        }
    }
    /// The one resource that an argument names.
    #[must_use]
    pub fn named<'a>(&self, input: &'a Value) -> Option<&'a str> {
        let TargetSource::Fields(fields) = &self.source else {
            return None;
        };
        let mut given = fields.iter().filter_map(|f| input.get(f)?.as_str());
        let first = given.next()?;
        if first.is_empty() {
            return given.find(|v| !v.is_empty()).or(Some(first));
        }
        Some(first)
    }
    /// The files that a patch names.
    pub fn patched<'a>(&self, input: &'a Value) -> impl Iterator<Item = &'a str> {
        let patch = self.source == TargetSource::Patch;
        patch
            .then(|| patch_input_paths(input))
            .into_iter()
            .flatten()
    }
    /// The files that a call reads, or those that it writes.
    pub fn files<'a>(&self, input: &'a Value, write: bool) -> impl Iterator<Item = &'a str> {
        use TargetAction::{Edit, Grep, Read, Write};
        let touches = match self.action {
            _ if self.source == TargetSource::Patch => write,
            None | Some(Read | Grep) => !write,
            Some(Edit | Write) => write,
            Some(_) => false,
        };
        let paths = self.named(input).into_iter().chain(self.patched(input));
        paths.filter(move |_| touches)
    }
}

impl ToolContract {
    /// What a call does with its target, if any permission rule covers it.
    #[must_use]
    pub fn action(&self) -> Option<TargetAction> {
        self.target.as_ref()?.action
    }
    /// Whether the model `id`, without its vendor and effort, gets the tool.
    #[must_use]
    pub fn serves_model(&self, id: &str) -> bool {
        let models = self.models.as_ref();
        models.is_none_or(|m| m.iter().any(|pattern| glob_match(pattern, id)))
    }
    /// What makes the contract of a tool descriptor unusable, if anything.
    ///
    /// # Errors
    /// Names the field and what it needs.
    pub fn validate(&self) -> Result<(), &'static str> {
        let blank =
            |names: &[String]| names.is_empty() || names.iter().any(|n| n.trim().is_empty());
        if let Some(models) = &self.models
            && (blank(models) || models.iter().any(|m| *m != m.to_lowercase()))
        {
            return Err("`models` needs lower-case patterns");
        }
        let fields = match &self.target {
            Some(ToolTarget {
                source: TargetSource::Patch,
                action,
            }) => {
                if !matches!(action, None | Some(TargetAction::Edit)) {
                    return Err("a target in a patch only takes the action `edit`");
                }
                false
            }
            Some(ToolTarget {
                source: TargetSource::Fields(fields),
                ..
            }) => {
                if blank(fields) {
                    return Err("`target.source.fields` needs the names of arguments");
                }
                true
            }
            None => false,
        };
        if self.uri.is_some() && !fields {
            return Err("`uri` needs `target.source.fields`");
        }
        Ok(())
    }
}

/// The kind of a line in a patch that names a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PatchHeader {
    /// `*** Add File:`
    Add,
    /// `*** Delete File:`
    Delete,
    /// `*** Update File:`
    Update,
    /// `*** Move to:`
    Move,
}

/// The file that a line of a patch names.
#[must_use]
pub fn patch_header(l: &str) -> Option<(PatchHeader, &str)> {
    [
        ("*** Add File:", PatchHeader::Add),
        ("*** Delete File:", PatchHeader::Delete),
        ("*** Update File:", PatchHeader::Update),
        ("*** Move to:", PatchHeader::Move),
    ]
    .into_iter()
    .find_map(|(pre, k)| Some((k, l.strip_prefix(pre)?.trim())))
}

/// The files that the patch in the arguments of a call names.
pub fn patch_input_paths(input: &Value) -> impl Iterator<Item = &str> {
    ["patchText", "patch"]
        .into_iter()
        .find_map(|k| input.get(k).and_then(Value::as_str))
        .into_iter()
        .flat_map(|p| {
            p.lines().filter_map(|l| {
                patch_header(l.trim())
                    .map(|(_, p)| p)
                    .filter(|s| !s.is_empty())
            })
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;

    #[test]
    fn a_descriptor_declares_only_a_usable_contract() {
        let check = |v: Value| {
            let c: ToolContract = serde_json::from_value(v).map_err(|e| e.to_string())?;
            c.validate().map_err(str::to_owned)?;
            Ok::<_, String>(c)
        };
        let edit = check(json!({
            "target": {"source": {"fields": ["file"]}, "action": "edit"},
            "uri": "write", "models": ["gpt*"], "reports_matches": true,
        }));
        assert_eq!(edit.unwrap().action(), Some(TargetAction::Edit));
        check(json!({"target": {"source": "patch", "action": "edit"}})).unwrap();
        for (bad, why) in [
            (json!({"terminal_input": true}), "unknown field"),
            (json!({"target": {"source": {"fields": []}}}), "fields"),
            (json!({"target": {"source": {"fields": [" "]}}}), "fields"),
            (
                json!({"target": {"source": "patch", "action": "read"}}),
                "patch",
            ),
            (json!({"uri": "read", "target": {"source": "patch"}}), "uri"),
            (json!({"models": ["GPT*"]}), "models"),
        ] {
            let error = check(bad.clone()).unwrap_err();
            assert!(error.contains(why), "{bad}: {error}");
        }
    }
}
