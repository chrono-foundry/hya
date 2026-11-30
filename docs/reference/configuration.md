# Configuration Reference

The backend reads a TOML base configuration for model routing, agent pins,
permission rules, and extension settings. Set `--config <path>` on a command
to select a file, or set `HYA_CONFIG` for multiple commands. Hya uses the
flag first, then the environment variable, then `config.toml` in the
[resolved config directory](env-and-paths.md). Bundle files resolve beside
the selected file.

First-run startup writes a starter config when the selected file is missing.
If the default file is missing and a sibling `config.yaml` exists, startup
reports the legacy path and directs you to `hya-migration run`.

## 1. Core Backend Configuration (`config.toml` v3)

Set `schema_version = 3`. Unknown keys fail parsing except inside
bundle-owned and plugin-owned settings tables. For example, save the
following as `offline.toml` and run `hya --config ./offline.toml models`.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = "hya/offline"

[bundles.builtin]
profile = "bare"
```

### Top-level keys

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `schema_version` | `u32` | **Required (`3`)** | Format version of the base backend configuration. |
| `default_model` | `string` | First live model, else `hya/offline` | Default `provider/model` (optional `#effort` suffix) when no agent pin or `--model` flag applies. |
| `default_agent` | `string` | The `default_agent` of the enabled bundle that declares one (`hya-main` from `hya/core-agents`), else `"hya-bare"` (for example under `--bare`) | Default root Agent ID (`hya-main`, `hya-plan`, or an installed bundle agent). |
| `reasoning` | `string` | — | Global fallback thinking effort: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `providers` | `map<id, Provider>` | `{}` | Model provider routes, base URLs, keys, retry budgets, and model definitions during this rollout. |
| `provider_retry` | `ProviderRetry` | Defaults | Default retry/replay budget for every provider route (overridden per provider or via `HYA_PROVIDER_RETRY_*`). |
| `agents` | `map<id, AgentPref>` | `{}` | Per-agent pinned `model` and `reasoning` effort, by Agent id whatever bundle provides the Agent. |
| `roles` | `map<name, string \| string[]>` | `{}` | Named model references, role aliases, and ordered failover candidates. |
| `categories` | `map<name, string \| string[]>` | `{}` | Compatibility entries. A role with the same name takes precedence. |
| `bundles` | `BundlesConfig` | `{builtin: {profile: full, enable: [], disable: []}}` | Controls which of the 21 built-in bundles under `bundles/builtin/` load at startup, provider bundles included. |
| `permission` | `PermissionConfig` | `{model: default, rules: []}` | Default permission posture and ordered regex rules. |
| `mcp` | `map<name, McpServer>` | `{}` | Local stdio and remote HTTP MCP tool servers. |
| `plugins` | `map<id, PluginSpec>` | `{}` | Process-wide JSON-RPC stdio plugins and project plugin overrides. |
| `tools` | `{code?: {mode: normal \| with_tools \| only}}` | `{code: {mode: normal}}` | Core Code Mode (`packages/hya-code-mode`) mode setting. |
| `catalog_scopes` | `{max: usize, idle_ttl_secs: u64}` | `{max: 32, idle_ttl_secs: 1800}` | Cache size and idle timeout for per-Project bundle/plugin overlays. |
| `context` | `{token_accounting: auto \| provider \| estimate}` | `{token_accounting: auto}` | How the kernel measures context-window occupancy: `auto` trusts a route's reported usage while it stays plausible, `provider` always trusts it, `estimate` always counts locally. Applies whatever bundles are enabled; `HYA_TOKEN_ACCOUNTING` wins. An unknown value or key fails startup. |

---

### `bundles.builtin` (Composing `hya-bare` + 21 Built-in Bundles)

```toml
schema_version = 3

[bundles.builtin]
profile = "full"
enable = []
disable = ["hya/network", "hya/hashline"]
```

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `bundles.builtin.profile` | `"full" \| "bare"` | `"full"` | Base built-in bundle profile. Passing `--bare` on the CLI overrides this to `bare` with empty `enable`. |
| `bundles.builtin.enable` | `string[]` | `[]` | Built-in bundle IDs to enable selectively (for example `profile: bare` with `enable: [hya/loop]`). |
| `bundles.builtin.disable` | `string[]` | `[]` | Built-in bundle IDs to disable selectively (for example `[hya/network]` for air-gapped environments or `[hya/hashline]` to use standard core file tools). |

**Valid built-in bundle IDs (21):** `hya/hashline`, `hya/coding-extras`, `hya/multi-agent`, `hya/network`, `hya/agent-channels`, `hya/compaction`, `hya/plan`, `hya/goal`, `hya/loop`, `hya/workflow`, `hya/workspace-files`, `hya/session-title`, `hya/direct-shell` (the TUI's `!` shell commands), `hya/core-agents`, `hya/core-skills`, `hya/core-commands`, `hya/basic-tui-components`, and the provider bundles `hya/provider-anthropic`, `hya/provider-google`, `hya/provider-openai`, `hya/provider-grok`.

**Session titles.** `hya/session-title` titles every root session once, from its first prompt, when the session's first model turn starts: one call to the `hya-title` agent (billed as `purpose: title`), in `hya serve`, `hya exec`, and ACP sessions alike. A title the user set before the call returns wins. It requires `hya/core-agents`, which defines `hya-title`; a selection that enables it without `hya/core-agents` fails at startup. Disable it to turn automatic titles off; sessions then keep their default title:

```toml
[bundles.builtin]
disable = ["hya/session-title"]
```

---

### `providers.<id>`

```toml
[providers.anthropic]
kind = "anthropic"
base_url = "https://api.anthropic.com/v1"
api_key = "{env:ANTHROPIC_API_KEY}"
models = [
    "claude-sonnet-4-6",
    { id = "claude-opus-4-6", name = "Claude Opus 4.6", reasoning = true, limit = { context = 200000, output = 32000 } },
]
```

| Field | Type | Description |
| --- | --- | --- |
| `kind` | `string` | Required protocol: `openai` (alias `openai-compatible`, `openai-completion`) from the core, or a kind of an enabled provider bundle: `anthropic` (`hya/provider-anthropic`), `google` (`hya/provider-google`), `openai-response` or `openai-codex` (`hya/provider-openai`), `grok-build` (`hya/provider-grok`). A provider whose top-level `kind` (or saved OAuth credential's `oauth_type`) is not provided by any enabled bundle is marked unsupported; a per-model `kind` override targeting an unavailable bundle skips only that model while keeping the provider's other servable partitions online ([Where provider kinds come from](../guide/models-and-providers.md#where-provider-kinds-come-from)). Protocol-specific CLI/session headers (Grok `x-xai-*` / `x-grok-*` and Codex `chatgpt-account-id`) are scoped strictly to partitions matching the provider's own `kind` or saved OAuth credential type and are never leaked onto foreign mixed-protocol gateway partitions. |
| `base_url` | `string` | Base HTTP(S) URL of the provider API. |
| `api_key` | `string` | Optional inline key, `"{env:VAR_NAME}"`, or `"{file:/abs/path}"`. Overridden if a key is saved in `~/.config/hya/auth/<id>.yaml` via `hya login` or `/key`. Stored OAuth credentials verify their `oauth_type` on every refresh and refuse cross-issuer token transmission until routes reload. |
| `models` | `list` | List of model ID strings or override objects (`{id, kind?, name?, limit?: {context?, output?}, reasoning?, modalities?: {input?: [...]}}`). If empty/omitted, Hya fetches `<base_url>/models` into the local model cache. |

---

### `agents.<id>`

Each agent ID can have an optional `model` string and optional `reasoning`
effort string. An agent ID applies across built-in and bundle agents. Hya
writes saved model pins back to the base file while preserving its
comments and formatting.

A model string may name `provider/model#effort` or `@role`. A role
accepts one model string, one alias, or an array of candidates including
aliases. Hya expands aliases in list order, rejects cycles and unknown
aliases, and allows up to eight role levels. The first servable candidate
is used and later candidates remain available for failover.

```toml
[roles]
deep = ["anthropic/claude-opus-4-6#high", "openai/gpt-5"]
review = "@deep"

[agents.hya-main]
model = "@review"
reasoning = "high"

[agents.hya-scout]
model = "openai/gpt-5-mini"
reasoning = "low"
```

---

### `permission`

```toml
[permission]
model = "default"

[[permission.rules]]
target = "command"
selector = '^cargo (check|test)\b'
permission = "allow"
```

| `permission.model` | Behavior |
| --- | --- |
| `default` | Evaluates `rules` in order (last match wins). Unmatched read-only & `task` tools are allowed; edits, MCP calls, web fetches, and `bash` commands ask. |
| `allow` | Any matching `deny` rule blocks; everything else runs without asking (including outside directories). |
| `strict` | Any matching `deny` rule blocks; everything else asks unless previously saved with *Always allow*. |
| `danger` | Allows everything immediately, bypassing even `deny` rules (same as `--yolo`). |

---

### `mcp.<server>` & `tools.code`

```toml
[mcp.local-stdio]
command = ["npx", "-y", "@modelcontextprotocol/server-memory"]
env = { API_TOKEN = "{env:MY_TOKEN}" }
timeout_ms = 30000
enabled = true

[mcp.remote-http]
url = "https://mcp.example.com/mcp"
transport = "sse"

[tools.code]
mode = "normal"
```

---

### `plugins.<id>`

Use `command` (array of strings) or `plugin_dir` (path string for a
Claude adapter) to declare a process. A Bun declaration can select the
bundled adapter with `kind = "bun"`. Other optional fields are `kind`
(`rust`, `bun`, or `claude`), `enabled` (boolean, default true for a new process),
`timeout_ms` (integer), and `env` (table of strings). The `config` table
reaches the child process as a JSON object in `HYA_PLUGIN_CONFIG_JSON`.
A project plugin keeps its manifest command when the base config only
provides `enabled` and/or `config` for its ID. Omitted enablement preserves
the manifest value.

```toml
[plugins.analyzer]
enabled = true

[plugins.analyzer.config]
strict = true
max_files = 500
```

## 2. Per-bundle configuration

Put bundle settings under `[bundles."<namespace>/<name>"]` in the base
file. Hya also reads an external TOML table from
`bundles/<namespace>/<name>.toml` beside the base file, or
`<project>/.hya/bundles/<dir>/config.toml` for a project bundle.
Both ID segments must be nonempty, use ASCII letters, digits, dots,
underscores, or hyphens, and cannot be `.` or `..`.

Tables merge recursively. Inline scalar and array values replace external
values. Set `[bundles."hya/network".webfetch]` and `enabled = false`
to override just the external `webfetch.enabled` value.

Native code receives the merged table as JSON through
`HostCatalogReader::bundle_config(bundle_id)`. Bundle subprocesses receive
`HYA_BUNDLE_CONFIG_FILE`, which points to the external file or a private
copy of the merged TOML when inline values or interpolation are applied.
`HYA_BUNDLE_CONFIG_DIR` identifies the external file's directory.
Use `{env:VAR}` or `{file:/path/to/secret}` as a whole string in bundle
settings, MCP environment values, or provider keys. Relative file
references resolve from the backend's working directory.

| Built-in Bundle | Config Path | Keys & Defaults |
| --- | --- | --- |
| `hya/network` | `~/.config/hya/bundles/hya/network.toml` | `webfetch: { enabled: true, allow_private_networks: false }`, `websearch: { enabled: true, provider: exa \| parallel, endpoint?, key? }` |
| `hya/workspace-files` | `~/.config/hya/bundles/hya/workspace-files.toml` | Optional `references:` map of local paths or Git repositories injected into prompts as `<available_references>` and auto-approved for `ExternalDirectory` |
| `hya/coding-extras` | `~/.config/hya/bundles/hya/coding-extras.toml` | `formatter: false \| true \| map<name, { command, extensions, environment?, disabled? }>`, `lsp: true \| false \| map<name, { command, extensions, disabled?, env?, initialization? }>` |
| `hya/compaction` | `~/.config/hya/bundles/hya/compaction.toml` | `compaction: { keep_recent: 6, summary_max_tokens: 4096 }` (`summary_max_tokens` caps the terminal handoff `hya/multi-agent` writes; `token_accounting` moved to `config.toml` `context.token_accounting`; leaving it here fails each turn) |
| `hya/goal` | `~/.config/hya/bundles/hya/goal.toml` | `goal: { evaluator_model?: "provider/model" }` |
| `hya/loop` | `~/.config/hya/bundles/hya/loop.toml` | `loop: { evaluator_model?: "provider/model" }` (falls back to `hya/goal`'s `goal.evaluator_model` when unset) |
| `hya/multi-agent` | `~/.config/hya/bundles/hya/multi-agent.toml` | `subagents: { max_concurrency: 100, per_run_budget: 1024, per_team_turn_budget: 1024, per_team_message_budget: 1024 }` |

Example (`~/.config/hya/bundles/hya/network.toml`):

```toml
[webfetch]
enabled = true

[websearch]
enabled = true
provider = "exa"
key = "{env:EXA_API_KEY}"
```

---

## 3. TUI Structure Configuration (`tui.toml` v2 & `tui.json`)

`~/.config/hya/tui.toml` controls which UI panels and status bars the TUI draws (`version = 2`). Run `/config init` inside Hya to generate a commented template, and `/config reload` after editing.

*(Runtime preferences like color theme, Vim mode, custom `/keybind` shortcuts, and saved n-ary `paneLayout` trees (`version: 4`) are stored in `~/.config/hya/tui.json`.)*

```toml
version = 2
preset = "statusline"   # minimal | statusline | dock | workspace

[startup]
enabled = true
resources = "compact"   # "compact" | "full"
sections = ["context", "skills", "commands", "mcp", "bundles", "extensions"]
quiet = false           # true shows only warnings/errors

[statusline]
enabled = true
placement = "below"     # "below" | "band"
segments = ["model", "mode", "cwd", "git", "ctx", "tokens"]

[composer]
style = "box"           # "box" | "band"
border_info = []        # e.g. ["model", "mode"] in minimal preset

[composer.paste]
collapse_lines = 10     # Fold pasted text longer than N lines into a chip (0 disables)
collapse_chars = 1000   # Fold pasted text longer than N characters
wrap = true             # Wrap chips in <attachment> tags
image_resize = true     # Auto-convert/downscale large pasted images

[todos]
enabled = false         # Show open todo rows above input in single-column presets
max_rows = 3            # 1..=6

[panes."hya/multi-agent#subagents"]
enabled = false         # Dynamic bundle pane contributed by hya/multi-agent

[sidebar]
enabled = false         # true enables the tiled workspace layout

[commands]
skill_commands = true   # Show /skill:<name> entries in the "/" completion menu
```

### Valid statusline segments

`model`, `mode`, `ctx`, `connection`, `agent`, `cwd`, `git`, `tokens`, `session`. When the terminal window narrows, `session`, `tokens`, `git`, `cwd`, and `agent` drop first so `model`, `mode`, `ctx`, and `connection` always remain visible.
