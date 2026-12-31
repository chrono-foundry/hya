//! The contracts of the tool names that hya itself defines. They belong to the
//! mount point: whichever provider serves `edit`, the kernel treats it as an
//! edit, and no bundle escapes the rules for `bash` by replacing it.
use crate::tool::TargetSource;
use crate::tool::{
    Action, ResolvedTool, TargetAction, ToolContract, ToolPermission, ToolTarget, UriAccess,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
};

/// The built-in tool that also serves the URIs of an agent without file access.
pub(crate) const URI_READER: &str = "read";

static CONTRACTS: LazyLock<BTreeMap<&str, Arc<ToolContract>>> = LazyLock::new(|| {
    use TargetAction::{Edit, Glob, Grep, Read, Skill, WebFetch, WebSearch, Write};
    let target = |target| ToolContract {
        target: Some(target),
        ..ToolContract::default()
    };
    let patch = ToolTarget {
        source: TargetSource::Patch,
        action: Some(Edit),
    };
    let contracts = [
        (
            URI_READER,
            ToolContract {
                uri: Some(UriAccess::Read),
                ..target(ToolTarget::fields(["path", "filePath"], Some(Read)))
            },
        ),
        (
            "write",
            ToolContract {
                uri: Some(UriAccess::Write),
                ..target(ToolTarget::fields(["path", "file_path"], Some(Write)))
            },
        ),
        (
            "edit",
            target(ToolTarget::fields(["path", "file_path"], Some(Edit))),
        ),
        (
            "apply_patch",
            ToolContract {
                models: Some(vec!["gpt*".into(), "*codex*".into()]),
                ..target(patch)
            },
        ),
        // Its files can be restored. No rule for edits ever covered this name.
        (
            "patch",
            target(ToolTarget {
                source: TargetSource::Patch,
                action: None,
            }),
        ),
        (
            "grep",
            ToolContract {
                reports_matches: true,
                ..target(ToolTarget::fields(["path", "filePath"], Some(Grep)))
            },
        ),
        ("glob", target(ToolTarget::fields(["path"], Some(Glob)))),
        (
            "lsp",
            target(ToolTarget::fields(["path", "filePath"], None)),
        ),
        ("skill", target(ToolTarget::fields(["name"], Some(Skill)))),
        (
            "webfetch",
            target(ToolTarget::fields(["url"], Some(WebFetch))),
        ),
        (
            "websearch",
            target(ToolTarget::fields(["query"], Some(WebSearch))),
        ),
        ("bash", ToolContract::default()),
        (
            "job",
            ToolContract {
                terminal_input: true,
                ..ToolContract::default()
            },
        ),
    ];
    contracts
        .into_iter()
        .map(|(name, contract)| (name, Arc::new(contract)))
        .collect()
});

#[must_use]
pub fn contract(name: &str) -> Option<Arc<ToolContract>> {
    CONTRACTS.get(name).cloned()
}

/// The built-in tools that can be turned off one by one.
pub const SWITCHABLE: [&str; 8] = [
    "write", "edit", "bash", "grep", "job", "skill", "todo", "rewrite",
];

/// Which of its own tools hya leaves out.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BuiltinSwitches {
    off: BTreeSet<String>,
    no_tools: bool,
}

impl BuiltinSwitches {
    /// Without the tools `off`, each of them one of [`SWITCHABLE`].
    #[must_use]
    pub fn without(off: impl IntoIterator<Item = String>) -> Self {
        Self {
            off: off.into_iter().collect(),
            no_tools: false,
        }
    }
    /// No tool of any provider reaches a model.
    #[must_use]
    pub fn no_tools() -> Self {
        Self {
            off: BTreeSet::new(),
            no_tools: true,
        }
    }
    #[must_use]
    pub fn leaves_no_tools(&self) -> bool {
        self.no_tools
    }
    #[must_use]
    pub fn turns_off(&self, name: &str) -> bool {
        self.no_tools || self.off.contains(name)
    }
}

/// What a call of the tool `name` does, for a check that has no tool at hand.
#[must_use]
pub fn operation(name: &str) -> Option<Action> {
    if name == "bash" {
        return Some(Action::Bash);
    }
    let target = CONTRACTS.get(name)?.target.as_ref()?;
    // Only the call tells whether a patch names files.
    let known = target.source != TargetSource::Patch;
    target.action.filter(|_| known).map(TargetAction::action)
}

/// `tool`, with the contract that its name has.
#[must_use]
pub fn bound(mut tool: ResolvedTool) -> ResolvedTool {
    let name = tool.tool.name();
    if let Some(contract) = contract(name) {
        // An MCP tool keeps the rules for its server.
        if name == "bash" && tool.permission != ToolPermission::Mcp {
            tool.permission = ToolPermission::Command;
        }
        tool.contract = contract;
    }
    tool
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tool::{Resource, Tool, ToolCtx, ToolError};
    use futures::future::BoxFuture;
    use hya_domain::domain::ToolSchema;
    use serde_json::{Value, json};

    struct Named(&'static str);
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> ToolSchema {
            crate::fixtures::object_tool(self.0, "")
        }
        fn execute<'a>(
            &'a self,
            _: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async { Ok(input) })
        }
    }

    fn tool(name: &'static str, permission: ToolPermission) -> ResolvedTool {
        bound(ResolvedTool::new(Arc::new(Named(name)), permission))
    }

    #[test]
    fn a_name_brings_its_rules_to_any_provider() {
        let edit = tool("edit", ToolPermission::Tool);
        for input in [
            json!({"path": "a"}),
            json!({"file_path": "a"}),
            json!({"path": "", "file_path": "a"}),
        ] {
            let call = edit.invocation(&input).unwrap();
            let file = (Action::Edit, Resource::Path("a".into()));
            assert_eq!(call.permission(), file, "{input}");
        }
        // Without the argument, rules for the whole action still apply.
        let call = edit.invocation(&json!({})).unwrap();
        assert_eq!(call.operation(), Some(Action::Edit));
        assert_eq!(call.resource, None);

        let bash = tool("bash", ToolPermission::ReadOnly);
        let call = bash.invocation(&json!({"command": "ls"})).unwrap();
        assert_eq!(call.operation(), Some(Action::Bash));
        assert!(bash.invocation(&json!({})).is_err());

        let patch = json!({"patchText": "*** Begin Patch\n*** Delete File: a\n*** End Patch"});
        let apply = tool("apply_patch", ToolPermission::Tool);
        assert_eq!(apply.patched(&patch), ["a"]);
        assert_eq!(apply.invocation(&patch).unwrap().operation(), None);
        assert_eq!(operation("apply_patch"), None);
        // Without files in the patch, `path` names the one it edits.
        let call = apply.invocation(&json!({"path": "a", "diff": "x"}));
        let file = (Action::Edit, Resource::Path("a".into()));
        assert_eq!(call.unwrap().permission(), file);
        // The files of `patch` are only recorded.
        let other = tool("patch", ToolPermission::Tool);
        assert!(other.patched(&patch).is_empty());
        let target = other.contract.target.as_ref().unwrap();
        assert_eq!(target.files(&patch, true).collect::<Vec<_>>(), ["a"]);
        assert!(
            tool("ns__apply_patch", ToolPermission::Tool)
                .patched(&patch)
                .is_empty()
        );
    }

    #[test]
    fn a_tool_without_a_contract_is_a_plain_one() {
        let call = tool("ns__edit", ToolPermission::Tool);
        let call = call.invocation(&json!({"path": "a"})).unwrap();
        assert_eq!((call.operation(), call.resource), (None, None));
    }
}
