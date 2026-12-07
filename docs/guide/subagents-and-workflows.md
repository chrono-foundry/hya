# Subagents & Workflows

When a task has several moving parts—searching multiple subsystems at once, implementing two modules in parallel, or running a structured *plan → code → review* pipeline—Hya doesn't have to cram everything into one giant chat thread.

You have two ways to coordinate multi-step work:

- **Subagents** for flexible, ad-hoc delegation during a conversation.
- **Workflows (`*.hya.md`)** for repeatable, multi-stage pipelines you can run from the TUI or CLI.

## Built-in agent roles

Hya includes five built-in roles tailored to different jobs:

| Agent ID | Where it runs | What it does |
| --- | --- | --- |
| **`hya-main`** *(default)* | Main chat | Full coding lead—reads, edits, runs shell commands, and delegates to helpers. |
| **`hya-plan`** | Main chat | **Read-only planner.** Explores code and drafts a plan without editing files or running shell commands (`/agent hya-plan`). |
| **`hya-task`** | Subagent | General-purpose worker—reads, edits, runs tests, and can spawn one nested layer of helpers. |
| **`hya-scout`** | Subagent | **Fast read-only researcher.** Searches and reads files so raw search logs stay out of your main chat. |
| **`hya-reviewer`** | Subagent | **Code reviewer.** Inspects diffs and runs check commands, blocked from modifying files. |

> **Tip:** Open **`/agent`**, highlight any role (like `hya-scout`), and press **`m`** to pin a fast, inexpensive model and **`t`** to set its thinking effort—while keeping `hya-main` and `hya-reviewer` on your strongest reasoning model.

## Delegating to subagents

You don't need special commands to use subagents—just ask naturally in chat:

```text
Spin up two scout subagents in parallel: have one trace how auth tokens are minted, and have the other check rate limiting. Summarize what both find.
```

How Hya keeps helpers fast and tidy:

- **Isolated context & concise handoffs:** Each helper gets its own clean context window (named like `main/hya-scout-suzuran`) and returns a short summary report to `hya-main` when finished, keeping noisy grep outputs and build logs out of your main session.
- **Clean parent ⇄ child channels:** Helpers report strictly to the agent that spawned them (up to two nested levels: `main` → child → grandchild) rather than talking over one another.
- **Zero-cost sleep & instant wake:** Once a helper finishes and reports back, Hya parks it at zero token cost. If `hya-main` (or you) sends a follow-up question to that same helper later, it wakes right back up with its saved handoff memory instead of starting cold.

### Inspecting and steering helpers (`/subagents`)

Click any `task` card in your conversation to jump straight into a helper's session (`Esc` returns to `hya-main`), or run **`/subagents`** to open the live Subagents panes beside your chat:

- **Watch live or finished runs:** Use **Up/Down** to read any helper's streaming transcript; press **`Ctrl+A`** (or `/subagents archived`) to include finished helpers.
- **Steer a helper directly:** Press **`s`** (or run `/subagents steer <session> <message>`) to nudge an active helper—or wake a sleeping one with a follow-up instruction.
- **Stop a runaway helper:** Press **`Esc`** on an empty composer inside the viewer (or run `/subagents interrupt <session>`) to cancel a helper turn without stopping your main chat.

## Repeatable multi-stage Workflows (`*.hya.md`)

When you want a predictable pipeline every time—for instance, a scout investigates a bug, a task worker writes the fix and tests, and a reviewer checks for regressions—define a **Workflow**.

Hya discovers `*.hya.md` files automatically from `<project>/.hya/workflows/` (when checkout trust is `all`), `~/.config/hya/workflows/`, and installed bundles (including the built-in `plan-impl-review` workflow). Here is a complete example you can save as `.hya/workflows/ship-fix.hya.md`:

```markdown
---
kind: Workflow
name: ship-fix
description: Investigate a bug, implement a tested fix, and review the diff.
inputs:
  bug: Short description of the bug to fix.
nodes:
  plan:
    title: Investigate & plan
    agent: hya-scout
    directive: Investigate {{input.bug}} and write a concrete fix plan.
  implement:
    title: Implement & test
    agent: hya-task
    directive: Apply the upstream fix plan and run the relevant test suite.
  review:
    title: Review patch
    agent: hya-reviewer
    directive: Review the diff against {{input.bug}} and flag any edge cases.
---
flowchart TD
  plan --> implement
  implement --> review
```

Stages connected with `-->` pass their handoff output forward automatically, and stages linked with `&` (such as `plan --> backend & frontend`) run **in parallel**.

### Running Workflows in Hya or from the terminal

Inside the TUI, browse and launch Workflows with **`/workflow`** (or `/workflows`):

```text
/workflow list
/workflow select ship-fix
/workflow run bug="Reset password button stays disabled after error"
/workflow state
```

From your terminal or CI scripts, use `hya workflow`:

```sh
hya workflow list
hya workflow info ship-fix
hya workflow run ship-fix --input bug="Reset password button stays disabled"
```

Add `--json` to `hya workflow run` for machine-readable output, or install the multi-stage showcase bundle with `hya bundle install hya/argus-example -y` to see parallel review and verification gates in action.

To author custom Workflows with loop verifiers, conditional edges, and per-stage model overrides, see [Authoring Skills, Commands & Workflows](../developers/authoring-skills-and-workflows.md). For subagent concurrency pools and team limits, see [Concurrency, Limits & Diagnostics](../advanced/tuning.md).
