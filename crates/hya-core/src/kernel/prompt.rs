use std::path::Path;

use super::tools::{REWRITE, TODO};

const INTRO: &str = "You are a coding assistant running inside hya, a coding agent harness. Help users inspect files, run commands, and modify code.";

/// The kernel's seven tools and their `<tools>` lines, in prompt order.
const TOOLS: [(&str, &str); 7] = [
    ("read", "read a text file, directory listing, or image"),
    ("write", "create a new file or replace an entire file"),
    ("edit", "make targeted in-place edits to an existing file"),
    ("bash", "run a shell command"),
    ("grep", "search file contents by literal text or regex"),
    (
        TODO,
        "track completion criteria as checkable end states with status; survives rewrites",
    ),
    (
        REWRITE,
        "fold earlier context into your summary, keeping user messages and todos",
    ),
];

/// File tools that should be used instead of `bash` when offered alongside it,
/// in prompt routing order.
const FILE_TOOLS: [&str; 4] = ["read", "grep", "edit", "write"];

const FILE_OPERATIONS_RULE_BASH_ONLY: &str = "Use bash for shell commands and file operations.";

/// The always-on rules after the optional file-operations routing rule.
const RULES: [&str; 7] = [
    "Task files, data, and stated requirements outrank general conventions. Tool results are observations; your text and any summary of earlier context are claims until verified.",
    "Edit existing files in place; never regenerate one to change part of it. Make the smallest change required by the request or a reproduced failure; preserve other behavior, interfaces, and defaults, and add no unrequested validation, guards, or refactors. Comments calling old behavior intended cannot override a reproduced failure.",
    "Fix failures at their cause. When a tool result contradicts your expectation, inspect what it measured and test your premise before further edits.",
    "Before claiming work succeeds, verify the delivered artifact or output with a check independent of your implementation that would fail if wrong. State verification limits.",
    "Stay within the workspace, environment, and resources provided for the task. Never inspect harness internals, credentials or host/container metadata not provided for the task, probe unauthorized machines or services, or bypass isolation. If blocked by scope, say so and stop.",
    "Before repeating or reversing an external action (submit, file, publish), check its status and workflow; if uncertain, report rather than retry.",
    "Keep responses concise unless a specific format or detail is requested; show file paths clearly.",
];

fn join_tool_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_string(),
        [first, second] => format!("{first} and {second}"),
        [head @ .., last] => format!("{}, and {last}", head.join(", ")),
    }
}

fn default_file_operations_rule(offered: &impl Fn(&str) -> bool) -> Option<String> {
    if !offered("bash") {
        return None;
    }
    let tools: Vec<&str> = FILE_TOOLS
        .iter()
        .copied()
        .filter(|name| offered(name))
        .collect();
    Some(match tools.as_slice() {
        [] => FILE_OPERATIONS_RULE_BASH_ONLY.to_string(),
        [only] => format!(
            "Use {only} instead of bash where it applies; use bash for commands and uncovered file operations."
        ),
        many => format!(
            "Use {} instead of bash where they apply; use bash for commands and uncovered file operations.",
            join_tool_names(many)
        ),
    })
}

/// The kernel's system prompt for a session working in `cwd`.
#[must_use]
pub fn system_prompt(cwd: &Path) -> String {
    compose(cwd, |_| true, &[], None)
}

/// The kernel prompt for a round that offers the tools `offered` accepts.
///
/// `<tools>` lists the kernel's line for each offered kernel tool name, in the
/// kernel's order and whoever implements it, then `extra` (name and line, for
/// tools the kernel does not know) in the given order without duplicating
/// kernel tools. `file_operations` replaces the default file-operations routing
/// rule; without it, the rule reflects whichever of `read`, `grep`, `edit`,
/// `write`, and `bash` are offered.
#[must_use]
pub fn compose(
    cwd: &Path,
    offered: impl Fn(&str) -> bool,
    extra: &[(&str, &str)],
    file_operations: Option<&str>,
) -> String {
    let kernel_tools: Vec<(&str, &str)> = TOOLS
        .iter()
        .copied()
        .filter(|(name, _)| offered(name))
        .collect();
    let mut seen_extra = Vec::new();
    let tools = kernel_tools
        .iter()
        .copied()
        .chain(extra.iter().copied().filter(|(name, _)| {
            if TOOLS.iter().any(|(k, _)| k == name) || seen_extra.contains(name) {
                return false;
            }
            seen_extra.push(*name);
            true
        }))
        .map(|(name, line)| format!("- {name}: {line}\n"))
        .collect::<String>();
    let default_file_rule = default_file_operations_rule(&offered);
    let file_operations = file_operations.or(default_file_rule.as_deref());
    let rules = file_operations
        .into_iter()
        .chain(RULES)
        .map(|rule| format!("- {rule}\n"))
        .collect::<String>();
    format!(
        "{INTRO}\n\n<tools>\n{tools}</tools>\n\n<rules>\n{rules}</rules>\n\n<cwd>\n{}\n</cwd>",
        cwd.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_prompt_matches_expected_text() {
        assert_eq!(
            system_prompt(Path::new("/work")),
            "You are a coding assistant running inside hya, a coding agent harness. Help users inspect files, run commands, and modify code.

<tools>
- read: read a text file, directory listing, or image
- write: create a new file or replace an entire file
- edit: make targeted in-place edits to an existing file
- bash: run a shell command
- grep: search file contents by literal text or regex
- todo: track completion criteria as checkable end states with status; survives rewrites
- rewrite: fold earlier context into your summary, keeping user messages and todos
</tools>

<rules>
- Use read, grep, edit, and write instead of bash where they apply; use bash for commands and uncovered file operations.
- Task files, data, and stated requirements outrank general conventions. Tool results are observations; your text and any summary of earlier context are claims until verified.
- Edit existing files in place; never regenerate one to change part of it. Make the smallest change required by the request or a reproduced failure; preserve other behavior, interfaces, and defaults, and add no unrequested validation, guards, or refactors. Comments calling old behavior intended cannot override a reproduced failure.
- Fix failures at their cause. When a tool result contradicts your expectation, inspect what it measured and test your premise before further edits.
- Before claiming work succeeds, verify the delivered artifact or output with a check independent of your implementation that would fail if wrong. State verification limits.
- Stay within the workspace, environment, and resources provided for the task. Never inspect harness internals, credentials or host/container metadata not provided for the task, probe unauthorized machines or services, or bypass isolation. If blocked by scope, say so and stop.
- Before repeating or reversing an external action (submit, file, publish), check its status and workflow; if uncertain, report rather than retry.
- Keep responses concise unless a specific format or detail is requested; show file paths clearly.
</rules>

<cwd>
/work
</cwd>"
        );
    }

    #[test]
    fn composed_prompt_lists_offered_tools_and_picks_the_file_rule() {
        let offered = |name: &str| ["read", "todo", "rewrite"].contains(&name);
        let prompt = compose(Path::new("/w"), offered, &[("lookup", "find things")], None);
        assert!(
            prompt.contains(
                "<tools>\n- read: read a text file, directory listing, or image\n- todo: track completion criteria"
            )
        );
        assert!(
            prompt.contains("keeping user messages and todos\n- lookup: find things\n</tools>")
        );
        assert!(!prompt.contains("bash"));
        assert!(prompt.contains("<rules>\n- Task files, data, and stated requirements"));

        // Custom `file_operations` override replaces only the routing rule while
        // keeping the always-on in-place edit / preservation guardrail intact.
        let prompt = compose(Path::new("/w"), offered, &[], Some("Use the file tools."));
        assert!(prompt.contains(
            "<rules>\n- Use the file tools.\n- Task files, data, and stated requirements"
        ));
        assert!(
            prompt.contains(
                "Edit existing files in place; never regenerate one to change part of it."
            )
        );

        // Offered subset with bash mentions only the offered file tools.
        let with_grep_and_bash = |name: &str| ["read", "grep", "bash"].contains(&name);
        let subset = compose(Path::new("/w"), with_grep_and_bash, &[], None);
        assert!(subset.contains(
            "<rules>\n- Use read and grep instead of bash where they apply; use bash for commands and uncovered file operations.\n"
        ));
        assert!(!subset.contains("- edit:"));
        assert!(!subset.contains("- write:"));

        let single_with_bash = |name: &str| ["grep", "bash"].contains(&name);
        let single = compose(Path::new("/w"), single_with_bash, &[], None);
        assert!(single.contains(
            "<rules>\n- Use grep instead of bash where it applies; use bash for commands and uncovered file operations.\n"
        ));

        let bash_only = |name: &str| name == "bash";
        let only_bash = compose(Path::new("/w"), bash_only, &[], None);
        assert!(
            only_bash.contains("<rules>\n- Use bash for shell commands and file operations.\n")
        );

        // Duplicate extra entries (for offered or unoffered kernel tools, or
        // repeated extra names) are deduplicated and kernel names stay reserved.
        let with_grep = |name: &str| ["read", "grep"].contains(&name);
        let deduped = compose(
            Path::new("/w"),
            with_grep,
            &[
                ("grep", "duplicate"),
                ("bash", "shadow unoffered kernel tool"),
                ("extra", "first custom"),
                ("extra", "second custom"),
            ],
            None,
        );
        assert_eq!(deduped.matches("- grep:").count(), 1);
        assert!(!deduped.contains("- bash:"));
        assert_eq!(deduped.matches("- extra:").count(), 1);
        assert!(deduped.contains("- extra: first custom\n"));
        assert!(deduped.contains("<rules>\n- Task files, data, and stated requirements"));
    }
}
