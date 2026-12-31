//! Integration tests for `hya-core`; each module covers one area.

mod kernel;
mod reasoning_deadline_guard;
mod replay_bare;
mod standard_tools;

use hya_backend::core_kernel::kernel::{prompt, tools};
use hya_native_v3_wire::domain::ToolSchema;

/// The tools of a bare session, as the model sees them.
fn bare_tools() -> Vec<ToolSchema> {
    let builtin = hya_builtins::tools::builtin().into_iter();
    let kernel = [tools::todo_schema(), tools::rewrite_schema()];
    builtin.map(|tool| tool.schema()).chain(kernel).collect()
}

/// The system prompt that comes with `bare_tools`.
fn bare_prompt(workdir: &std::path::Path) -> String {
    let registry = hya_builtins::tools::standard_registry().snapshot();
    let rule = prompt::shell_rule("bash", &["read", "grep", "edit", "write"]);
    let lead = registry.lead_lines();
    prompt::compose(workdir, |_| true, lead, &[], Some(&rule))
}
