# Built-in Tools, Agents & Bundles

This page lists every tool, agent role, first-party bundle, and optional extra bundle shipped with Hya.

---

## 1. Core `hya-bare` Tools & Code Mode (including `--bare`)

The standard tools live in `hya-core`. Hya registers the native runtime in `crates/hya-code-mode` when [Code Mode is enabled](configuration.md#toolscode-and-toolscodejudge).

| Tool | Default permission | What it does |
| --- | --- | --- |
| `read` | Allow *(inside Project)* | Read text files (with `LINE#HASH` anchors when `hya/hashline` is enabled; standard verbatim/offset text when disabled or under `--bare`), images (`png`/`jpeg`/`gif`/`webp`), directories, internal handles (`artifact://`, `skill://`, `local://`), and any registered custom URI scheme via `HandleRouter`. |
| `write` | Ask | Create or overwrite a file on disk, `local://<name>`, or any registered writable custom URI scheme (post-edit formatting/LSP run via hooks rather than hardcoded calls). |
| `edit` | Ask | Edit an existing file via standard exact text replacement (`hya-bare`) or content-hashed `LINE#HASH` anchors (`hya/hashline`). |
| `bash` | Ask (`command`, alias `shell`) | Execute a shell command (`hya-core` kernel primitive; supports `timeout`, `cwd`, run-budget yielding, and coding output caps). |
| `grep` | Allow | Search file contents with a regex or literal pattern (returns `path:line:text` in `hya-bare` or hashline-anchored matches when `hya/hashline` is enabled). |
| `todo` | Allow | Replace/update the session's ordered checklist (`pending`, `in_progress`, `completed`, `blocked`). Permanently kernel-exclusive; cannot be overridden. |
| `rewrite` | Allow | Fold earlier steps in the current turn behind a clean marker while preserving user messages and todos. Permanently kernel-exclusive; cannot be overridden. |
| `skill` | Allow (`read_only`) | Load the full body of a discovered or bundled `SKILL.md` by name. |
| `code-mode__run` | Ask *(opt-in via `tools.code.mode`)* | Run a traced JavaScript async program calling `tools.*`. The script can use `agent()` or `agents.run` when a tool with `ToolPermission::Task` is registered. |

### Paged `read` and bounded `grep`

The core file tools stream text and share search workers so large repositories
can be inspected alongside other calls. In a bare session, call
`read({"path":"src/main.rs","offset":101,"limit":20})` for lines 101–120.
Pass the returned `metadata.nextOffset` as the next offset. For a directory,
`read({"path":"src","offset":1,"limit":20})` returns its first 20 entries
in alphabetical order, with `/` appended to directory names before sorting.

- `read` requires a string `path`. Its optional positive integer `offset`
  defaults to 1. The optional positive integer `limit` caps the page and
  defaults to 200 for directories. Text output is subject to the 50 KiB
  coding output budget. The result has string `title` and `output` fields.
  Page metadata includes a string `path`. A text page reports integer `lineStart`, `lineEnd`,
  and `totalLines`. A directory page reports string array `entries` and
  integer `offset` and `totalEntries` with `type: "directory"`. Both report boolean `truncated` and
  integer-or-null `nextOffset`. Totals cover the entire source. Lines split on
  LF and a final unterminated line counts. Text must be valid UTF-8 throughout.
  The first 8 KiB are checked for image signatures. Valid UTF-8 text may contain NUL bytes.
- `grep({"pattern":"TODO","path":"src","literal":true,"limit":10})` searches
  permitted files for up to 10 matching lines. The required `pattern` and
  optional `path` and `glob` are strings. `path` defaults to the workdir.
  The optional booleans `literal` and `ignoreCase` default to false.
  Optional integer `context` defaults to 0 and is clamped to 0–5.
  Optional integer `limit` defaults to 50 and ranges from 1 to 200.
  Results include an integer `total`, an array of `{file, line, text}`
  matches, and `metadata` with integer `matches` and `files`, boolean
  `truncated`, and `display.groups` for grouped match and context rows.
  Each group has a string `path` and rows with an integer `line`, string
  `text`, and boolean `isMatch`. The result has string `title` and
  `output` fields. Metadata may include string array `warnings` and boolean
  `displayTruncated`.

Core searches use one process-wide pool of up to eight workers, capped by
available hardware parallelism. A scan yields between chunks of directory
entries or file buffers. Directory searches check each candidate and ignore
file against the session's compiled permission snapshot before opening it.
Grep refreshes file and external-directory permissions between chunks and
before rendering. Revoked hits free slots in the match limit during the scan.
Ignore sources must be regular files in the authorized scope. Each source is
limited to 1 MiB and 10,000 physical lines, including comments and blank lines.
An explicit descendant deny such as `Read(private/**)` can prune a directory.
Filename rules such as `Read(.env)` and `Read(*.pem)` are checked per file.

For tool implementations, `hya_core::scan_pool::schedule` takes a
`Send + 'static` step returning `Poll<T>` and returns a Tokio oneshot
receiver. A pending step rejoins the queue and a dropped receiver stops the
scan at the next step boundary. `hya_core::line_window::read_line_window`
takes a buffered reader, a zero-based half-open line range, a byte cap, and
a cancellation token. It returns the retained UTF-8 prefix and the exact
line count. These host-side helpers are available for the `hya/hashline`
port tracked by HT-17.1 (CHR-168).

---

## 2. Registry Tools (Full mode — 23 bundle tools + core `bash` & `skill`)

In full mode, Hya loads all of its native tool bundles (`hya/hashline`, `hya/coding-extras`, `hya/multi-agent`, `hya/network`, `hya/agent-channels`, `hya/plan`, and `hya/workflow` — all over Lockstep Native ABI v2) alongside core `bash`, `skill`, and the kernel-exclusive `todo` and `rewrite`.

### `hya/hashline` (Content-Hashed File Tools — `overrides: hya/bare`)

`hya/hashline` is a Lockstep Native ABI v2 bundle ([`hya/hashline`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/hashline), `schema_version: 2`, exported via `export_native_bundle_v2!` / `hya_native_register_v2`) that overrides `hya-bare`'s standard `read`, `write`, `edit`, and `grep` with `HashlineRuntime`-backed `LINE#HASH` line-addressed primitives. Custom URI schemes delegate generically through `HandleRouter` (`DynamicUriHandler` / `UriSchemaHandler`), and post-edit formatting/LSP run through host/bundle hooks rather than hardcoded library calls.

**Opting out (falling back to standard `hya-bare` file tools):**

```toml
# ~/.config/hya/config.toml
schema_version = 3

[bundles.builtin]
profile = "full"
disable = ["hya/hashline"]
```

When `hya/hashline` is disabled (or under `--bare` / `profile = "bare"`), `hya/hashline` is not loaded and `hya-bare`'s standard `read`, `write`, `edit`, and `grep` take over cleanly.

| Tool | Default permission | Descriptor / Overrides | What it does |
| --- | --- | --- | --- |
| `read` | Allow (`read_only`, `protected: true`) | `tools/read.json` (`overrides: hya/bare`) | Read UTF-8 files with `LINE#HASH` anchors (or `raw: true`), directories, images/PDFs, internal handles, and custom `HandleRouter` URIs. |
| `write` | Ask (`tool`) | `tools/write.json` (`overrides: hya/bare`) | Atomic whole-file write with optional copied hashline prefix stripping, `local://` scratch handles, and writable custom `HandleRouter` URIs. |
| `edit` | Ask (`tool`) | `tools/edit.json` (`overrides: hya/bare`) | Strict hashline edits (`replace`, `append`, `prepend` by `LINE#HASH` anchor, or `replace_text`) with stale-anchor recovery. |
| `grep` | Allow (`read_only`) | `tools/grep.json` (`overrides: hya/bare`) | Regex or literal content search returning hashline-anchored matches and recording recovery snapshots. |

### `hya/coding-extras` (Workspace Search, Patching, User Questions, LSP & Formatters)

`hya/coding-extras` is a Lockstep Native ABI v2 bundle ([`hya/coding-extras`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/coding-extras), `schema_version: 2`, `capabilities: [tools, hooks, services]`, exported via `export_native_bundle_v2!` / `hya_native_register_v2`) that packages workspace ergonomics, code intelligence, and automatic post-edit formatting/diagnostics on top of `hya-bare`.

**Configuration & Usage:**

Configure formatters and LSP language servers in `~/.config/hya/bundles/hya/coding-extras.toml` (see the official repository example for additional fields):

```toml
[formatter.rustfmt]
command = ["rustfmt", "$FILE"]
extensions = [".rs"]

[lsp.rust-analyzer]
command = ["rust-analyzer"]
extensions = [".rs"]
```

Set `formatter = false` or `lsp = false` to disable either subsystem, or disable the entire bundle in `~/.config/hya/config.toml` with `bundles.builtin.disable = ["hya/coding-extras"]`.

**Tools (7):**

| Tool | Default permission | Descriptor / Aliases | What it does |
| --- | --- | --- | --- |
| `ls` | Allow (`read_only`) | `tools/ls.json` | List directory entries as a compact tree (skipping ignored directories). |
| `glob` | Allow (`read_only`) | `tools/glob.json` | Fast breadth-first filename glob matching (up to 100 matches, 30s traversal cap). |
| `find` | Allow (`read_only`) | `tools/find.json` | Structured directory/file search with 30s traversal cap. |
| `apply_patch` | Ask (`tool`) | `tools/apply_patch.json` (hidden alias `patch`) | Multi-file unified patch tool (advertised automatically to `gpt*` / `*codex*` models; hidden alias `patch` works for all models). |
| `ask_user` | Interactive (`interactive`) | `tools/ask_user.json` (hidden alias `question`) | Ask the user structured multiple-choice or free-text questions. |
| `lsp` | Allow (`read_only`) | `tools/lsp.json` | Query language servers (`goToDefinition`, `findReferences`, `hover`, `documentSymbol`, `workspaceSymbol`, `goToImplementation`, `prepareCallHierarchy`, `incomingCalls`, `outgoingCalls`). |
| `project_activity` | Allow (`read_only`) | `tools/project_activity.json` | Inspect recent activity across sessions in the current Project. |

**Service & Native Hook Interfaces:**

- **Service (`lsp-formatter`):** Implements `hya_runtime_abi::NativeService`. Reads `formatter` (`bool | map<name, { command, extensions, environment, disabled }>`) and `lsp` (`bool | map<name, { command, extensions, disabled, env, initialization }>`) from `hya/coding-extras` bundle config on `start()`, reports readiness via `health()`, and shuts down spawned LSP server subprocesses on `stop()`.
- **Post-Edit Hook (`coding-extras.post-edit` on `HookPoint::ToolExecuteAfter`):** Intercepts successful non-noop `write` and `edit` results for both standard `hya-bare` file tools (`metadata.path`) and `hya/hashline` file tools (`metadata.path` / `metadata.filediff.file`), runs the configured formatter while preserving any UTF-8 BOM, notifies LSP (`touch_file`), and attaches LSP error diagnostics to `metadata.diagnostics` and the tool `output` text.
- **Interactive Visibility Hook (`coding-extras.ask-user-visibility` on `HookPoint::ToolVisibility`):** Inspects `ToolVisibilityInput.interaction_available` and returns `ToolVisibilityOutcome::Hide { tools: ["ask_user"] }` whenever no interactive human receiver is connected.

### `hya/multi-agent` (Subagents, Resident Supervision & Team Control — Native ABI v2)

`hya/multi-agent` ([`hya/multi-agent`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/multi-agent), Lockstep Native ABI v2, `schema_version: 2`, `capabilities: [tools, hooks, services, apis]`) packages Hya's multi-agent orchestration subsystem—the team supervisor, subagent tools, built-in worker agents (`hya-task`, `hya-scout`, `hya-reviewer`), session fences, handle naming, the subagent concurrency governor, terminal handoffs, projection folding, and the member and user control APIs—running solely over `Arc<dyn HostRuntime>`. With the bundle disabled no supervisor, governor or spawn queue runs and `task`, `wait`, `report` and `archive` are not registered.

**Usage & Configuration:**
- Enabled after installing the `default` profile (`profile = "full"`); disable via `bundles.builtin.disable = ["hya/multi-agent"]` in `~/.config/hya/config.toml` (or `--bare`) to remove subagent tools and worker agents. Code Mode exposes `agent()` and `agents.run` whenever a registered tool supplies `ToolPermission::Task`.
- Configure subagent limits in `~/.config/hya/bundles/hya/multi-agent.toml`:
  ```toml
  [subagents]
  max_concurrency = 100
  per_run_budget = 1024
  per_team_turn_budget = 1024
  per_team_message_budget = 1024
  ```
- Example tool call:
  ```json
  {
    "tool": "task",
    "input": {
      "tasks": [
        { "agent": "hya-scout", "handle_prefix": "scout", "description": "Find auth routes", "prompt": "Locate all auth handlers and return path:line references." }
      ]
    }
  }
  ```

**Tools (6):**

| Tool | Default permission | Descriptor | What it does |
| --- | --- | --- | --- |
| `list_agents` | Allow (`read_only`) | `tools/list_agents.json` | List spawnable agent definitions in the active catalog (`{ "agents": [...] }`). |
| `search_agent` | Allow (`read_only`) | `tools/search_agent.json` | Search available agents by keyword (`{ "query": string }`). |
| `task` | Allow (`task`) | `tools/task.json` | Spawn one or more episodic resident subagents in parallel (`tasks[]`, `wait?: boolean`). |
| `archive` | Allow (`task`) | `tools/archive.json` | Stop and archive a child subagent (`{ "target": string, "reason"?: string }`); wakes again on follow-up mail. |
| `wait` | Allow (`read_only`) | `tools/wait.json` | Block until direct child subagents finish/report (`{ "targets"?: string[], "mode"?: "any" \| "all", "timeout_secs"?: integer }`); with `hya/agent-channels` loaded it also returns when new mail reaches the caller's inbox, and acknowledges the mail it returns. |
| `report` | Allow *(subagents only)* | `tools/report.json` | Submit a subagent's terminal report (`{ "result": string, "outcome"?: "done" \| "failed" }`); ends the turn. The parent reads it through `wait`; with `hya/agent-channels` loaded it is also delivered as mail on the parent DM, and without it the parent's next prompt carries it. A second report in one episode is refused. |

**Interfaces exposed by `hya/multi-agent`:**
- **Built-in Subagents (3):** `hya-task` (full toolset, `can_spawn: [hya-task, hya-scout, hya-reviewer, hya-plan]`), `hya-scout` (read-only), and `hya-reviewer` (read-only + `bash`, `can_spawn: [hya-scout]`).
- **Service (`multi-agent`):** Implements `NativeService` and runs the team supervisor: `start` recovers member fences from the previous run, `runtime.restored` starts the recovered episodes, and `stop` ends them within the host's drain deadline. Member fences are claims under `SESSION_FENCE_CLAIMS` (`"hya/session-fence"`, key = member session id); team checkpoints live in `bundle_state` under `"hya/multi-agent"`.
- **Hook (`multi-agent`):** One `NativeHook` on `turn.admit` (refuses client turns on members), `turn.stop`, `session.close.before` (refuses member deletion; archives a member through the supervisor), `run.headless` (live-subagent and root-driver lines for `hya exec`), `session.restore` (the "Interrupted subagents" restore line), `runtime.restored`, `tool.visibility` (hides `report` at depth 0 and the orchestration tools at the depth cap), `message.user.before`, `session.end`, `event`, `tool.execute.after`, and `model.stream.permit` (the governor). It declares the point `hya/multi-agent:spawn`, invoked once per created member with `{parent, child}`.
- **Projection Reducer (`ProjectionReducer`):** Observes `hya/agent-channels` (`mail_sent`, `mail_consumed` set inbox lengths and cursors) and folds `hya/multi-agent` `Event::Extension` records (`member_spawned`, `member_status_changed`, `member_finished`, `agent_registered`, `agent_activity_changed`, `resident_work_started`, `resident_work_finished`, `agent_heartbeat`, `subagent_reported`, `handoff_committed`, `agent_archived`, `agent_restarted`) into `projection.extensions["hya/multi-agent"]`.
- **`NativeBundleApiHandler` (`apis`):**
  - `GET /v2/sessions/{id}/bundles/hya%2Fmulti-agent/members` & `GET /v2/bundles/hya%2Fmulti-agent/api/members?session=<id>` → `{ "root", "roster": [...], "archived": [...], "members": [...] }`
  - `POST /v2/sessions/{id}/bundles/hya%2Fmulti-agent/archive` & `POST /v2/bundles/hya%2Fmulti-agent/api/archive` (`{ "session": "<id>" }`) → `{ "handle", "cancelledTurn", "descendants" }`
  - `POST /v2/sessions/{id}/bundles/hya%2Fmulti-agent/steer` (`{ "text": string }`) & `POST /v2/bundles/hya%2Fmulti-agent/api/steer` (`{ "session": "<id>", "text": string }`) → `{ "from" }`
  - Member endpoints that `hya/workflow` drives (session scope = the lead): `POST /members/preflight` (`{wanted}`), `POST /members/root-activity` → `{id}` and `DELETE /members/root-activity/{id}`, `POST /members/spawn` (`{caller, agent, label, route?, system_context?}`) → `{session, handle, member}`, `POST /members/{member}/activate` (`{directive, system_context?, route?}`) → `{status: "done" | "failed" | "cancelled", output_text, route_outcomes}`, `DELETE /members/{member}`, `POST /members/{member}/release`, and `POST /members/revive` (`{handle, mail?}`; `mail`: the `/send` body that wakes the member, committed in the revival's batch) → `{revived, sent?}` (`sent`: that mail's `/send` reply).

### `hya/plan` (Interactive Plan Mode — Native ABI v2)

`hya/plan` packages Hya's read-only planning workflow as a self-contained native ABI v2 bundle ([`hya/plan`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/plan), `id: hya/plan`), combining the `hya-plan` agent, the `plan_exit` approval tool, and its `tool.visibility` native hook so plan mode can be enabled or disabled independently without hardcoding plan logic in `hya-engine`.

**Usage:**
- In interactive TUI/WebUI sessions, switch to the planner with `/agent hya-plan` (or configure `default_agent = "hya-plan"`). When planning finishes, `hya-plan` calls `plan_exit` to request user approval before implementation begins.
- In headless runs (no interactive interaction receiver), the bundle's `tool.visibility` hook automatically hides `plan_exit` from advertised tool schemas and nested tool listings.
- Disable the bundle in `config.toml` via `bundles.builtin.disable = ["hya/plan"]` (or run `hya --bare`).

**Interfaces exposed by `hya/plan`:**
- **Tool `plan_exit`** (hidden alias `plan`, permission `Tool`):
  - Input schema: `{ "plan": string (required), "title"?: string, "summary"?: string }`.
  - Output: `{ "approved": boolean, "action": "approved" | "declined", "title": string, "plan": string, "summary"?: string, "feedback"?: string }`.
- **Agent `hya-plan`** (`role: main`): read-only (`resource_view.deny: [write, edit, apply_patch, bash]`), may spawn `hya-scout`, `hya-task`, and `hya-reviewer`.
- **Native Hook `tool.visibility`** (`plan_exit_visibility`): receives `ToolVisibilityInput { session, agent, candidate_tools, interactive }` and returns `ToolVisibilityOutcome::Hide { tools: ["plan_exit"] }` when `interactive == false`, or `ToolVisibilityOutcome::Preserve` otherwise.

| Tool | Default permission | What it does |
| --- | --- | --- |
| `plan_exit` | Interactive | Hand off a completed plan from `hya-plan` for user approval (hidden alias `plan`; hidden automatically in headless runs by `hya/plan`'s `tool.visibility` native hook). |

### `hya/network` (Web Access & Air-Gapped Control)

`hya/network` ([`hya/network`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/network), native ABI v2) owns all internet-access tools (`webfetch`, `websearch`) and their search backend configuration outside `hya-tool` and `hya-app`.

| Tool | Hidden Alias | Default permission | What it does |
| --- | --- | --- | --- |
| `webfetch` | `fetch` | Ask | Fetch an HTTP(S) URL as `markdown`, `text`, or `html` (up to 5 MiB, default 30s timeout capped at 120s). Blocks loopback, link-local/IMDS, and RFC 1918 / ULA private IPs by default (including DNS resolution and every HTTP redirect hop), re-checks `Action::WebFetch` permission on cross-origin redirects, scrubs URLs from transport errors, and honors cancellation during I/O. |
| `websearch` | `search` | Ask | Search the web via Exa (`x-api-key` header, default, no key required) or Parallel (`Authorization: Bearer` header). Caps response bodies at 5 MiB, disables redirects, scrubs secrets/URLs from transport errors, and honors cancellation during I/O. |

- **Per-bundle configuration (`~/.config/hya/bundles/hya/network.toml`, see the official repository example for additional fields):**
  ```toml
  [webfetch]
  enabled = true
  allow_private_networks = false  # fail-closed SSRF protection (default)

  [websearch]
  enabled = true
  provider = "exa"                # exa | parallel
  # endpoint = "https://mcp.exa.ai/mcp"
  # key = "{env:EXA_API_KEY}"
  ```
- **Air-gapped mode:** Disable the bundle in `~/.config/hya/config.toml` to remove `webfetch`, `websearch`, `fetch`, and `search` cleanly from the runtime without loading `libhya_network`:
  ```toml
  schema_version = 3

  [bundles.builtin]
  profile = "full"
  disable = ["hya/network"]
  ```
- **Interface definitions:**
  - `webfetch` input schema: `{ "url": string, "format"?: "text" | "markdown" | "html", "timeout"?: number }`
  - `websearch` input schema: `{ "query": string, "numResults"?: number, "livecrawl"?: "fallback" | "preferred", "type"?: "auto" | "fast" | "deep", "contextMaxCharacters"?: number }`
  - Native ABI v2 exports (`hya_native_register_v2`): tools `webfetch` & `websearch`, service `hya/network:service` (`NativeService` reading `HostCatalogReader::bundle_config("hya/network")`), and visibility hook `hya/network:visibility` (`HookPoint::ToolVisibility`).

### `hya/agent-channels` (Parent ⇄ Child Team Messaging, Mailbox & `channel://` URI Schema)

`hya/agent-channels` ([`hya/agent-channels`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/agent-channels), Lockstep Native ABI v2) unifies team mailbox delivery, declarative vertical channel policies (`unit-default` and `parent-dm-default`), the `channel://` `UriSchemaHandler`, in-turn unread-mail steering (`HookPoint::ToolExecuteAfter`), and read-only session `BundleApi` inspection endpoints into a single native+static bundle running solely over `Arc<dyn HostRuntime>`.

| Tool | Default permission | Descriptor / Overrides | What it does |
| --- | --- | --- | --- |
| `send` | Allow (`tool`) | `tools/send.json` | Send mail to a child's `#DM`, a parent (`^parent`), or a unit leader's `#announce` group channel (reviving archived direct children). |
| `list_channel` | Allow (`read_only`) | `tools/list_channel.json` | List the caller's visible channels, unread message counts, and direct-child heartbeat status. |

`wait` and `report` belong to `hya/multi-agent`: with this bundle loaded, `wait` also wakes on mail and `report` is delivered as mail on the parent DM.

- **Usage & configuration:**
  - Loaded after installing the `default` profile (`profile = "full"`); disable with `bundles.builtin.disable = ["hya/agent-channels"]` or `--bare` to omit team channels, `channel://` resolution, and unread-mail steering.
  - Agents read channel history through the standard `read` tool (`read channel://<id>` or `read channel://<id>?last=N`, or `read channel://<member-handle>` for a DM alias). Because `ChannelUriSchemaHandler` registers directly on `HandleRouter`, `channel://` reads work identically whether `hya/hashline` `read` or standard `hya-bare` `read` is active. An agent whose view has no `read` still gets one that serves only the registered URI schemes (no file access); its description lists each scheme with the handler's own description.
  - Example:
    ```json
    { "tool": "send", "input": { "channel": "main/scout-1", "body": "check crates/hya-engine" } }
    { "tool": "read", "input": { "path": "channel://DM-aB12Cd34?last=5" } }
    ```
- **Interface definitions:**
  - **Manifest capabilities:** `runtime: { kind: native, abi_version: 2, crate_dir: native, capabilities: [tools, hooks, services, schemas, apis] }` plus the channel templates as `assets:` `channels/unit-default.yaml` and `channels/parent-dm-default.yaml`.
  - **URI schema (`UriSchemaHandler`):** `channel://<id>[?last=N]` (read-only; clamps `last` to `1..=50`, default `1`; returns `text/plain` messages plus structured metadata `{ type: "channel", channel, count, unreadRemaining, warning }` and commits `mail_consumed`).
  - **Native hooks (`NativeHook`):** a contract hook on `turn.admit` and `run.headless` (the unread-root-mail line of `hya exec`), and `unread-mail-steer` on `HookPoint::ToolExecuteAfter`, which splices `[NEW MAIL · answer or acknowledge via dm]` notices into successful non-`wait`/`report` tool results and stages `mail_consumed` for atomic commit with `ToolResult`.
  - **Projection reducer (`ProjectionReducer`):** Folds `hya/agent-channels` `Event::Extension` records (`channel_created`, `channel_joined`, `mail_sent`, `mail_consumed`) into `projection.extensions["hya/agent-channels"]` (`{ mail, inboxes, channels, cursors }`), and observes `hya/multi-agent` roster facts (member registration and archive) for group membership.
  - **`POST /send`** (session scope = the sender): `{ "to", "kind": "message" | "announcement", "body" }` → the mail receipt; the one send path other bundles (multi-agent report delivery, user steer, revive) use.
  - **Session `BundleApi` endpoints** (`/v2/sessions/{session}/bundles/hya%2Fagent-channels/...`):
    - `GET /channels` (`channels.list`) → `{ "channels": [{ "id", "kind", "can_speak", "peer", "unread" }], "team": [{ "handle", "status", "last_active_seconds" }] }`
    - `GET /channels/{channel}/messages?last=N` (`channels.messages`, read-only peek without advancing cursor, `last` default `20`, max `100`) → `{ "channel", "count", "unread_remaining", "warning", "messages": [{ "from", "body" }] }`
    - `GET /inbox` (`channels.inbox`, read-only) → `{ "handle", "cursor", "total", "unread": [{ "from", "channel", "body" }] }`
    - `GET /team-status` (`channels.team_status`) → `{ "members": [{ "handle", "status", "last_active_seconds" }] }`

---

## 3. Built-in Agents (`hya/core-agents`, `hya/multi-agent` & `hya/plan`)

Every agent comes from an enabled bundle, through the same catalog as an installed one. `hya/core-agents` declares `default_agent: hya-main`; when no enabled bundle declares a default agent (for example under `--bare`), the core's compiled-in `hya-bare` is the only agent and the default. `hya-main` declares `can_spawn: ["*"]` (every non-private agent of the catalog); `hya-title` is `private: true`.

| Agent ID | Bundle | Kind | Tool restrictions | When to use |
| --- | --- | --- | --- | --- |
| `hya-main` | `hya/core-agents` | Main *(default)* | Full toolset | Everyday coding, debugging, refactoring, and delegating subtasks. |
| `hya-plan` | `hya/plan` | Main | Read-only (blocks `write`, `edit`, `apply_patch`, `bash`) | Exploring code and designing a plan before changing any files. |
| `hya-task` | `hya/multi-agent` | Subagent *(default)* | Full toolset | Focused implementation or testing subtasks delegated via `task`. |
| `hya-scout` | `hya/multi-agent` | Subagent | Read-only (blocks edits, `bash`, `task`, `archive`) | Fast codebase search and reading without cluttering the main chat. |
| `hya-reviewer` | `hya/multi-agent` | Subagent | Blocks file edits (`write`, `edit`, `apply_patch`), allows `bash` | Reviewing patches and running check suites without modifying code. |
| `hya-title` | `hya/core-agents` | System *(private)* | Internal only | Makes the session title `hya/session-title` generates from your first prompt. |

*(Built-in workflow bundles also define private stage agents—`hya-goal-guide`, `hya-goal-verifier`, `hya-pir-planner`, `hya-pir-implementer`, and `hya-pir-reviewer`—used internally by Goal/Loop mode and the `plan-impl-review` Workflow.)*

---

## 4. Official default profile

The official `default` profile adds 21 independently released bundles to
the core. Install it with `hya bundle install --profile default -y` or the
release installer. See the [registry protocol](../extend/registry-protocol.md).

| Bundle ID | Source path | Runtime | Role |
| --- | --- | --- | --- |
| `hya/hashline` | [`hya/hashline`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/hashline) | Native ABI v2 (`cdylib`) | Hashline-addressed `read`, `write`, `edit`, and `grep` + `HashlineRuntime` (`overrides: hya/bare`, 4 tools). |
| `hya/coding-extras` | [`hya/coding-extras`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/coding-extras) | Native ABI v2 (`cdylib`) | Workspace search (`ls`, `glob`, `find`), `apply_patch`, `ask_user`, `lsp`, `project_activity`, `lsp-formatter` `NativeService`, and post-edit + visibility `NativeHook`s (7 tools). |
| `hya/multi-agent` | [`hya/multi-agent`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/multi-agent) | Native ABI v2 (`cdylib`) + TUI v2 | Subagent orchestration: the team supervisor service, 6 tools (`list_agents`, `search_agent`, `task`, `archive`, `wait`, `report`), 3 subagents (`hya-task`, `hya-scout`, `hya-reviewer`), session fences (`bundle_claim` under `hya/session-fence`), `ProjectionReducer`, one lifecycle hook, the declared point `hya/multi-agent:spawn`, `BundleApi` (`/members`, `/archive`, `/steer`, the member endpoints), and `@hya/tui-sdk` v2 `subagents` / `subagent-viewer` panes + `/subagents` command. |
| `hya/network` | [`hya/network`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/network) | Native ABI v2 (`cdylib`) | Web fetch and web search (`webfetch`, `websearch`) + per-bundle TOML and air-gapped disable. |
| `hya/agent-channels` | [`hya/agent-channels`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/agent-channels) | Native ABI v2 (`cdylib`) + static + TUI v2 | Unified team mailbox & channels (`send`, `list_channel`), `POST /send`, `channel://` `UriSchemaHandler`, `unread-mail-steer` `NativeHook`, read-only `BundleApi`, `ProjectionReducer`, default vertical channel policies (`unit-default`, `parent-dm-default`), and `@hya/tui-sdk` v2 renderers + unread mail status badge. |
| `hya/compaction` | [`hya/compaction`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/compaction) | Native ABI v2 (`cdylib`) | Context `Rewriter` (`shake` + `remote`) and `ProjectionReducer` (`Event::Extension`) before Kernel `Rewrite`. |
| `hya/workspace-files` | [`hya/workspace-files`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/workspace-files) | Native ABI v2 (`cdylib`) | [Filesystem and Git worktree endpoints](../protocol/README.md#workspace-files-and-worktrees) for frontend clients. |
| `hya/session-title` | [`hya/session-title`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/session-title) | Native ABI v2 (`cdylib`) | Titles a root session from its first prompt with one `hya-title` call when its first model turn starts (`event` hook + `TitleService`; requires `hya/core-agents`). Disabled, sessions keep their default title. |
| `hya/direct-shell` | [`hya/direct-shell`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/direct-shell) | Native ABI v2 (`cdylib`) | The `!` shell command: a `command.execute.before` hook runs a `/v2` shell turn as the user's own `bash` call; without it shell turns are refused. |
| `hya/plan` | [`hya/plan`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/plan) | Native ABI v2 (`cdylib`) + TUI v2 | Read-only `hya-plan` agent, `plan_exit` tool (alias `plan`), `tool.visibility` native hook, and `@hya/tui-sdk` v2 `plan_exit` card renderer + `Plan` status badge. |
| `hya/goal` | [`hya/goal`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/goal) | Native ABI v2 (`cdylib`) | Autonomous goal-mode driver `hya/goal:goal` (`hya goal`), `GoalDriverService`, 3 goal skills (`goal-contract`, `guided-goal`, `evaluator-prompt`), and 2 private helper agents (`hya-goal-guide`, `hya-goal-verifier`). |
| `hya/loop` | [`hya/loop`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/loop) | Native ABI v2 (`cdylib`) | Verifier/planner driver `hya/loop:loop` (`hya loop`), `LoopService`, and `loop-verifier-prompt` / `loop-planner-prompt` skills (`capabilities: [services, drivers]`). |
| `hya/core-agents` | [`hya/core-agents`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/core-agents) | Static | Default agent `hya-main` and the private `hya-title`; an ordinary catalog bundle. |
| `hya/core-skills` | [`hya/core-skills`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/core-skills) | Static | Built-in fallback skills (`agent-bundle-authoring`, `secure-self-update`). |
| `hya/core-commands` | [`hya/core-commands`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/core-commands) | Static | Built-in slash command templates (`/init`, `/review`). |
| `hya/workflow` | [`hya/workflow`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/workflow) | Native ABI v2 (`cdylib`) + TUI v2 | Workflow DAG execution, durable replay, `workflow` tool, `ProjectionReducer` (`extensions["hya/workflow"]`), `BundleApi` (`/workflows`, `/state`, `/command`), built-in `plan-impl-review` workflow + stage agents (`capabilities: [tools, services, apis]`), and `@hya/tui-sdk` v2 `workflows` pane + `/workflow` slash commands. |
| `hya/basic-tui-components` | [`hya/basic-tui-components`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/builtin/basic-tui-components) | Static + TUI v2 | Standard `@hya/tui-sdk` v2 panels (Projects sidebar/view, Sessions, Todos, Context, Jobs). |

**Select installed bundles.** `bundles.builtin` in `config.toml` selects a
runtime subset: `profile = "full"` (the default) enables installed bundles by
default, `profile = "bare"` enables none, `enable` adds bundles to `bare`, and
`disable` removes bundles from either. `--bare` always runs the empty set and
ignores `bundles.builtin`, including its `enable` list. A bundle that cannot
work without another declares it in `requires:` (see "Prerequisites and default
agent" in the [`hyabundle` Specification](../extend/hyabundle-spec.md)), and the
runtime reports and skips bundles with missing prerequisites.

| Bundle ID | `requires:` |
| --- | --- |
| every built-in bundle | none |

No built-in bundle declares a prerequisite: the composition matrix (Track P `T1.27`) runs each one alone on the empty set, and every cell passes. For example, `profile = "bare"` with `enable = ["hya/multi-agent"]` runs subagents without `hya/agent-channels` (workers' answers still reach the lead), and `enable = ["hya/workflow"]` loads without `hya/multi-agent`.

```toml
# ~/.config/hya/config.toml — bare plus plan mode and goal mode
schema_version = 3

[bundles.builtin]
profile = "bare"
enable = ["hya/plan", "hya/goal"]
```

---

## 5. Optional Extra & Example Bundles

The official registry publishes six optional bundles and runnable examples such as
`hya/argus-example`. Browse with `hya bundle search --remote ""` and install by
ID, for example `hya bundle install hya-extra/jev-model-router -y`.


| Bundle ID | What it adds |
| --- | --- |
| `hya-extra/zvec-grep` | Connects the `zvec-grep` semantic code search MCP server + guidance skill. |
| `hya-extra/scout` | Read-only `scout` subagent powered by semantic `zvec-grep` + `read`/`grep`/`glob`. |
| `hya-extra/jev-model-router` | `chat.params` hook that classifies task difficulty (easy/medium/hard) via TypeSafe Jev and routes models per session chain. |
| `hya-extra/model-fallback` | `model.fallback` hook providing per-model custom fallback chains when a provider fails before streaming. |
| `hya-extra/token-summary` | Adds a `token-summary__token_summary` tool and `GET /v2/sessions/{id}/bundles/hya-extra%2Ftoken-summary/usage` API reporting token spend across a whole team tree. |
| `hya-extra/orchestrator` | Main `orchestrator` agent that coordinates dedicated `orchestrator-scout`, `orchestrator-editor`, and `orchestrator-runner` workers via traced JavaScript workflow programs. |
