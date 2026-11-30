# ADR-0042: User-local permissions and Project trust

Date: 2026-11-30
Status: Accepted

## Context

Portable Project configuration can be checked into Git. Opening a checkout can
load its configuration and extensions, so authorization to do so must come
from the user. Tool, resource, and remembered permission rules also need one
representation so that a grant can be inspected and revoked in the same place
as a manually authored rule.

## Decision

Keep permission rules, persisted **Always Allow** grants, and Project trust in
`<config-dir>/permissions.toml` with `schema_version = 1`. Repository files
`.hya/config.toml` and `.hya/config.local.toml` forbid `[permission]` and
`permissions_file`. Portable configuration stays in `.hya/`. General-path
skills remain available from `<config-dir>/skills`, `~/.claude/skills`,
`~/.codex/skills`, and `~/.agents/skills`.

### File contract and usage

```toml
#:schema https://hya.ed-aisys.com/schema/v3/permissions.json
schema_version = 1
default_mode = "default"
bypass_ignores_deny = false
deny = ["Read(.env)"]
ask = ["Bash(git push *)"]
allow = ["Bash(git status)", "Bash(git diff *)", "mcp__docs__search"]
additional_directories = ["/home/alex/reference"]

[projects."/home/alex/src/app"]
trust = "all"
allow = ["WebFetch(domain:docs.rs)"]
```

`default_mode` is a string, `bypass_ignores_deny` is a boolean, and `deny`,
`ask`, and `allow` are arrays of rule strings. `additional_directories`
contains absolute directory paths. Project entries are keyed by canonical
absolute path. The Project policy combines user-wide rules and Project rules,
with the same precedence across both scopes. **Always Allow** appends an
ordinary rule to user-wide `allow` or `projects."<canonical_path>".allow`.
Writers use `toml_edit` under a sidecar lock and preserve the user's formatting
and comments. This replaces SQLite `saved_permission` as the durable store.

### Rule syntax and precedence

| Rule | Match |
| --- | --- |
| `Bash`, `Bash(git status)`, `Bash(git diff *)`, `Bash(re:^git (status\|diff)$)` | Any Bash call, an exact trimmed command, a glob over the trimmed command, or a Rust regex. A literal space before `*` is required in the command, so `ls *` matches `ls -la` and excludes `lsof`. |
| `Read(glob)` | Read and grep resources. Relative paths resolve against the call workdir. Leading `./` is optional. |
| `Edit(glob)`, `Write(glob)` | Edit covers edits and writes. Write covers writes. |
| `WebFetch(domain:docs.rs)`, `WebFetch(domain:*.example.org)`, `WebFetch(https://docs.rs/*)` | Exact host, subdomains of a host, or a URL glob. |
| `WebSearch`, `WebSearch(glob)` | Any web search or a matching query. |
| `mcp__github__*`, `Mcp(github:list_issues)` | Glob over the namespaced MCP tool name. |
| `Skill(name)`, `Tool(name)`, `my_plugin__run` | Skill name, tool name, or a bare tool identifier. |
| `ExternalDir(/tmp/output)` | A single exact directory as in ADR-0026. |

`*` matches any sequence of characters. A bare operation name addresses the
whole operation. Patterned rules require a concrete subject at invocation or
resource check time. File tools continue to enforce the Project boundary as a
separate check.

Evaluate `deny`, then `ask`, then `allow`. If no rule matches an
external-directory check, allow directories contained by
`additional_directories`. The selected mode supplies the remaining fallback.

| Mode | Fallback |
| --- | --- |
| `default` | Allow workspace read-only operations and ask for others. |
| `accept_edits` | Also allow workspace edits and writes. |
| `plan` | Allow read-only analysis and require approval for mutations. |
| `dont_ask` | Allow read-only operations and explicit grants. Reject decisions that require prompting. |
| `bypass` | Skip prompts and enforce explicit denials unless `bypass_ignores_deny = true`. |

The configuration rollout uses `bypass` for `--yolo` and the historical
`danger` label. Rust preserves legacy `Allow`, `Strict`, and `Danger`
models for existing callers. `Allow` auto-approves the fallback, `Strict`
asks, and legacy `Danger` bypasses all checks.

### Project trust

The TUI pauses before loading any Project configuration and asks the user
when a directory has no recorded trust decision.

| Trust | Effect |
| --- | --- |
| `none` | Refuse to open and exit. Selecting it in the modal closes the attempt without persisting a decision. Use `hya trust <dir> none` or edit `trust = "none"` to persist a block. |
| `limited` | Open the directory and session with general-path skills. Skip Project `.hya/` configuration, bundles, plugins, workflows, commands, and repository skills. |
| `all` | Load Project-local resources and use an isolated effective permission policy for the Project. |

Check each root of a multi-root Project independently. Any `none` rejects the
Project. Load Project-local resources only from roots marked `all`.

## Implementation

`hya-tool` compiles the policy once and evaluates it at invocation and resource
boundaries. A Project plane has its own policy slot. Derived session and call
planes see atomic replacements of that Project's policy. The host owns TOML
loading, trust decisions, and durable grant writes. The CLI, schema, migration,
and TUI modal ship in subsequent waves of the same rollout.
