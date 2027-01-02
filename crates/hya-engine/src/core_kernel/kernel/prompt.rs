use crate::tool::kernel::{REWRITE, TODO};
use std::path::Path;
const INTRO: &str = "You are a coding assistant running inside hya, a coding agent harness. Help users inspect files, run commands, and modify code.";
pub(crate) const KERNEL_TOOLS: [(&str, &str); 2] = [
    (
        TODO,
        "track completion criteria as checkable end states with status; survives rewrites",
    ),
    (
        REWRITE,
        "fold earlier context into your summary, keeping user messages and todos",
    ),
];
const RULES: [&str; 7] = [
    "Task files, data, and stated requirements outrank general conventions. Tool results are observations; your text and any summary of earlier context are claims until verified.",
    "Edit existing files in place; never regenerate one to change part of it. Make the smallest change required by the request or a reproduced failure; preserve other behavior, interfaces, and defaults, and add no unrequested validation, guards, or refactors. Comments calling old behavior intended cannot override a reproduced failure.",
    "Fix failures at their cause. When a tool result contradicts your expectation, inspect what it measured and test your premise before further edits.",
    "Before claiming work succeeds, verify the delivered artifact or output with a check independent of your implementation that would fail if wrong. State verification limits.",
    "Stay within the workspace, environment, and resources provided for the task. Never inspect harness internals, credentials or host/container metadata not provided for the task, probe unauthorized machines or services, or bypass isolation. If blocked by scope, say so and stop.",
    "Before repeating or reversing an external action (submit, file, publish), check its status and workflow; if uncertain, report rather than retry.",
    "Keep responses concise unless a specific format or detail is requested; show file paths clearly.",
];
const ACTION_WRITE: &str = "Use write for artifacts. Reconcile the content with source evidence. A write receipt confirms the write alone. ";
pub(crate) const WRITE_GUIDANCE: &str = "for artifacts. A write receipt confirms the write alone.";
/// A terminal task can use a narrow tool vocabulary without losing its
/// workspace or project policy. Never infer this mode from user content.
pub(crate) fn actions(cwd: &Path, write: bool) -> String {
    format!(
        "Follow the requested interface exactly. Group all currently independent reads \
         as separate calls in one response. Never join shell commands. Serialize changes \
         unless the task explicitly permits parallel changes and each is independent \
         even if another fails. In that case issue separate calls in one response. \
         Wait for every required result before dependent work. Check argument count, \
         identifiers, units, versions, constraints and totals before acting. Never \
         submit a guess.\n\
         {}\n{}\n{}\n{}\n\
         {}Verify through permitted interfaces. \
         Do not retry a denied check through another command. End briefly.\n<cwd>\n{}\n</cwd>",
        RULES[0],
        RULES[3],
        RULES[4],
        RULES[5],
        if write {
            ACTION_WRITE
        } else {
            "Reconcile the content with source evidence. "
        },
        cwd.display()
    )
}
/// `lead` and `extra` describe tools; `lead` and the tools of the kernel come
/// first.
#[must_use]
pub fn compose(
    cwd: &Path,
    offered: impl Fn(&str) -> bool,
    lead: &[(String, String)],
    extra: &[(&str, &str)],
    file_operations: Option<&str>,
) -> String {
    let tools = tool_lines(offered, lead, extra);
    let rules: String = file_operations
        .into_iter()
        .chain(RULES)
        .map(|r| format!("- {r}\n"))
        .collect();
    format!(
        "{INTRO}\n\n{tools}<rules>\n{rules}</rules>\n\n<cwd>\n{}\n</cwd>",
        cwd.display()
    )
}

pub(crate) fn tool_lines(
    offered: impl Fn(&str) -> bool,
    lead: &[(String, String)],
    extra: &[(&str, &str)],
) -> String {
    let lead = lead.iter().map(|(n, l)| (n.as_str(), l.as_str()));
    let mut seen = Vec::new();
    let tools: String = lead
        .chain(KERNEL_TOOLS)
        .filter(|(n, _)| offered(n))
        .chain(extra.iter().copied())
        .filter(|(n, _)| {
            let new = !seen.contains(n);
            seen.push(*n);
            new
        })
        .map(|(n, l)| format!("- {n}: {l}\n"))
        .collect();
    if tools.is_empty() {
        tools
    } else {
        format!("<tools>\n{tools}</tools>\n\n")
    }
}

/// The rule that sends file operations to `tools` rather than to `shell`.
#[must_use]
pub fn shell_rule(shell: &str, tools: &[&str]) -> String {
    match tools {
        [] => format!("Use {shell} for shell commands and file operations."),
        [a] => format!(
            "Use {a} instead of {shell} where it applies; use {shell} for commands and uncovered file operations."
        ),
        [h @ .., l] => format!(
            "Use {}{}{l} instead of {shell} where they apply; use {shell} for commands and uncovered file operations.",
            h.join(", "),
            if h.len() == 1 { " and " } else { ", and " },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_keep_workspace_receipt_and_verification_rules() {
        let prompt = actions(Path::new("/bounded"), true);
        for i in [0, 3, 4, 5] {
            assert!(prompt.contains(RULES[i]));
        }
        assert!(prompt.contains("<cwd>\n/bounded\n</cwd>"));
        assert!(prompt.contains("independent reads") && prompt.contains("Serialize changes"));
        assert!(prompt.contains("explicitly permits parallel changes"));
        assert!(prompt.contains("even if another fails"));
        assert!(prompt.contains("Do not retry a denied check"));
        assert!(!prompt.contains("- grep:"));
    }

    #[test]
    fn prompt_composes_tools_file_rules_and_deduplicates_extras() {
        let lead = ["read", "grep"].map(|n| (n.to_owned(), format!("{n} files")));
        let prompt = compose(
            Path::new("/w"),
            |n| ["grep", "rewrite", "custom"].contains(&n),
            &lead,
            &[("grep", "dup"), ("custom", "first"), ("custom", "second")],
            Some("Custom rule."),
        );
        assert!(prompt.contains("<tools>\n- grep: grep files\n- rewrite: "));
        assert!(prompt.contains("\n- custom: first\n</tools>"));
        assert_eq!(prompt.matches("- grep:").count(), 1);
        assert!(prompt.contains("<rules>\n- Custom rule.\n- Task files"));
        assert!(!prompt.contains("Serialize changes"));
        let without_tools = compose(Path::new("/w"), |_| false, &lead, &[], None);
        assert!(!without_tools.contains("<tools>"));

        assert_eq!(
            shell_rule("bash", &["read", "grep", "edit", "write"]),
            "Use read, grep, edit, and write instead of bash where they apply; use bash for commands and uncovered file operations."
        );
        assert!(
            shell_rule("sh", &["read", "grep"]).starts_with("Use read and grep instead of sh ")
        );
        assert!(shell_rule("bash", &["read"]).starts_with("Use read instead of bash where it"));
        assert!(shell_rule("bash", &[]).starts_with("Use bash for shell commands"));
    }
}
