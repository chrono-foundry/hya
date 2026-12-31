//! What a tool tells the kernel about its calls, so that nothing has to know
//! the tool by its name.
use crate::tool::{Action, Resource, glob_match, path::patch_input_paths};
use serde_json::Value;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolContract {
    pub target: Option<ToolTarget>,
    /// Whether it takes URIs of the registered schemes for a file.
    pub uri: Option<UriAccess>,
    /// Glob patterns of the only models that get the tool, if limited.
    pub models: Option<Vec<String>>,
    /// `metadata.display.groups` of a result lists the files it read.
    pub reports_matches: bool,
    /// A call with `op: "input"` types its `text` into the terminal of a job.
    pub terminal_input: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UriAccess {
    Read,
    Write,
}

/// The resource that a call works on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolTarget {
    pub source: TargetSource,
    /// Without one the call reads a file, but no permission rule covers it.
    pub action: Option<TargetAction>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TargetSource {
    /// The arguments that may name the resource, the preferred one first.
    Fields(Vec<String>),
    /// The files that the patch text in the arguments names.
    Patch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetAction {
    Read,
    Grep,
    Glob,
    Edit,
    Write,
    Skill,
    WebFetch,
    WebSearch,
}

impl TargetAction {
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
    pub(crate) fn resource(self, value: String) -> Resource {
        match self {
            Self::Read | Self::Grep | Self::Glob | Self::Edit | Self::Write => {
                Resource::Path(value)
            }
            Self::Skill => Resource::Skill(value),
            Self::WebFetch => Resource::Url(value),
            Self::WebSearch => Resource::WebSearch(value),
        }
    }
    pub fn writes_files(self) -> bool {
        matches!(self, Self::Edit | Self::Write)
    }
}

impl ToolTarget {
    pub fn fields<const N: usize>(fields: [&str; N], action: Option<TargetAction>) -> Self {
        Self {
            source: TargetSource::Fields(fields.map(str::to_owned).into()),
            action,
        }
    }
    /// The one resource that an argument names.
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
            None | Some(Read | Grep) => !write,
            Some(Edit | Write) => write,
            Some(_) => false,
        };
        let paths = self.named(input).into_iter().chain(self.patched(input));
        paths.filter(move |_| touches)
    }
}

impl ToolContract {
    pub fn action(&self) -> Option<TargetAction> {
        self.target.as_ref()?.action
    }
    /// Whether the model `id`, without its vendor and effort, gets the tool.
    pub fn serves_model(&self, id: &str) -> bool {
        let models = self.models.as_ref();
        models.is_none_or(|m| m.iter().any(|pattern| glob_match(pattern, id)))
    }
}
