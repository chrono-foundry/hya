# CLI Reference

`hya` is a single command-line binary. Running `hya` with no subcommand opens the interactive terminal UI and browser WebUI; passing a subcommand runs headless tasks, manages the background server, configures providers, or controls bundles and workflows.

---

## Quick command map

| Area | Commands |
| --- | --- |
| **Interactive UI** | `hya`, `hya --resume`, `hya --port <N>`, `hya --backend <URL>`, `hya --connect [<LINK>\|-]` |
| **Editor integration** | `hya acp` |
| **Headless runs** | `hya exec`, `hya -p` (`--prompt`), `hya loop` |
| **Background server** | `hya serve`, `hya serve start\|status\|stop\|restart` |
| **Remote relay** | `hya proxy`, `hya bridge`, `hya relay doctor`, `hya serve relay connect\|disconnect\|status\|link\|rotate` |
| **Configuration** | `hya config schema\|validate\|show\|paths`, `hya profile list\|show` |
| **Project trust and rules** | `hya trust set\|show\|list`, `hya permissions show\|list\|add\|revoke` |
| **Providers & auth** | `hya provider add\|list\|remove\|logout`, `hya login`, `hya oauth login\|status`, `hya models` |
| **Sessions** | `hya sessions`, `hya sessions archive\|unarchive`, `hya tail-session` |
| **Agents, Bundles & Workflows** | `hya agent list`, `hya bundle ...`, `hya workflow ...` |
| **Offline Migration (v1/v2 → v3)** | `hya-migration check`, `hya-migration run [--dry-run] [--backup-dir <DIR>]`, `hya-migration rollback --backup <DIR>` |
| **Self-update** | `hya update`, `hya update version` |

---

Enabled bundles can add their own commands (`cli:` in `bundle.yaml`, see **[`hyabundle` CLI commands](../extend/hyabundle-spec.md#cli-commands-cli)**). They appear in `hya --help` and disappear when their bundle is disabled; `hya --bare` has none from built-in bundles, `hya --pure` has none from user-installed bundles, and an enabled user-installed bundle with the same ID (or `overrides:`) cleanly shadows its non-preset first-party counterpart.

## Global options

```text
hya [OPTIONS] [COMMAND]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--config <PATH>` | `HYA_CONFIG` or the resolved `config.toml` | Use this base backend configuration, including for bundle command discovery and when starting a daemon. |
| `--profile <NAME>` | `HYA_PROFILE`, configured `profile`, or `default` | Select a standalone profile beside the active base config. |
| `--model <MODEL>` | Config `default_model` | Override the model for this run (`provider/model` or `provider/model#effort`). |
| `--effort <LEVEL>` | Model/agent default | Reasoning effort (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). Cannot be combined with a `#` suffix in `--model`. |
| `-p, --prompt <GOAL>` | — | Run headless **Goal mode** instead of opening the UI. |
| `--max-iterations <N>` | `6` | Maximum worker/judge rounds for `-p` Goal mode. |
| `--port <PORT>` | `3250` | Browser WebUI port on `127.0.0.1` when running bare `hya` (`0` picks any free port). |
| `--backend <URL>` | Auto-daemon | Connect bare `hya` to an existing server URL instead of finding or starting a local daemon. |
| `--connect [<LINK>\|-]` | — | Connect bare `hya` to a remote backend over a `hya://` relay link (`-` prompts without echoing; empty reads `$HYA_RELAY_LINK`). |
| `--relay-ca <PEM>` | — | Extra trusted TLS root certificate PEM file (with `--connect` or `serve --relay`). |
| `--transport <MODE>` | `auto` | Relay transport binding: `auto`, `grpc`, or `ws`. |
| `--allow-host <HOST>` | Loopback only | Extra `Host` header name accepted by the server (repeatable, e.g. `--allow-host hya.lan`). |
| `--resume [<ID>]` | — | Reopen a specific session ID in bare `hya`, or open the session picker when `<ID>` is omitted. |
| `--trust <all\|limited>` | Saved Project decision, otherwise limited for headless use | Apply an in-process trust override for this invocation. |
| `--yolo` | `false` | Select `bypass`. Skip prompts and honor explicit denials unless `bypass_ignores_deny` is enabled. |
| `--bare` | `false` | Run with the empty built-in bundle set (`bundles.builtin` and `HYA_BUILTIN_BUNDLES` are ignored; conflicts with `--bundles`) across `hya`, `hya serve` (including `start`/`restart` and daemon auto-start), `hya exec`, `-p`, `hya loop`, `hya acp`, `hya agent list`, `hya bundle list`, `hya oauth`, `hya provider`, and `hya models`: loads zero built-in bundles (so their contributed commands, such as `hya workflow` and `hya loop`, and their provider kinds/OAuth flows do not exist), exposes the 8 standard bare tools (`read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, `skill`) plus built-in `code-mode` (without `agent()`), uses the core's minimal `hya-bare` default agent (no enabled bundle declares `default_agent`), and retains `AGENTS.md`, disk skills, MCP, and user/project bundle/plugin adapters. Combine with `--pure` (`hya exec --bare --pure`) to also skip external `AGENTS.md`, disk skills, MCP, and user/project plugins. |
| `--bundles <SPEC>` | `HYA_BUILTIN_BUNDLES` or `config.toml` | Select which built-in first-party bundles (`bundles/builtin/`) are enabled for this run (conflicts with `--bare`). Propagates to auto-started daemons (`hya`, `hya acp`, `hya serve start\|restart`) and works across `serve`, `exec`, `-p`, `agent list`, `bundle list`, `oauth`, `provider`, `models`, and bundle-contributed CLI commands (`hya workflow`, `hya loop`). See **[Built-in bundle selection (`--bundles`)](#built-in-bundle-selection---bundles)** below for grammar, presets, and precedence. |
| `--pure` | `false` | Ignore external context (`AGENTS.md`, MCP servers, user/project bundles and their CLI/provider contributions, user/project plugins, disk skills, and `code-mode` sidecar) across runtime commands, `hya oauth`, and `hya models`. Can be combined with `--bare` or `--bundles`. |
| `--db <PATH>` | Command-dependent | SQLite database file path (`""` or `":memory:"` for in-memory on `exec` and foreground `serve`). |

### Built-in bundle selection (`--bundles`)

`--bundles <SPEC>` and `HYA_BUILTIN_BUNDLES=<SPEC>` let you compose `hya-bare` with any subset of first-party bundles without editing `config.toml`.

**Precedence (highest to lowest):**

1. `--bare` or `--bundles <SPEC>` (mutually exclusive; passing both is a CLI error)
2. `HYA_BUILTIN_BUNDLES=<SPEC>` (when set and non-empty)
3. `config.toml` `bundles.builtin` (defaults to `full`)

**Specification grammar (`<SPEC>`):**

- `bare` — zero built-in bundles (`profile: bare`).
- `full` — all 21 built-in bundles (`profile: full`).
- Comma-separated bundle tokens (additive on `bare` unless `full` is the first token):
  - **Bundle short names or full IDs:** e.g. `workflow` or `hya/workflow`, `provider-openai` or `hya/provider-openai`.
  - **Zero-compile / group presets:**
    - `static` / `presets`: `hya/core-agents`, `hya/core-skills`, `hya/core-commands`
    - `tui`: `hya/basic-tui-components`, `hya/core-agents`, `hya/core-skills`, `hya/core-commands`
    - `providers`: `hya/provider-anthropic`, `hya/provider-google`, `hya/provider-openai`, `hya/provider-grok`
  - **Negation (`-<name>` or `-<preset>`):** disables a bundle or preset group (e.g. `full,-network,-multi-agent` or `full,-providers,provider-openai`).
- **Automatic prerequisite closure:** enabling a built-in bundle automatically enables its manifest `requires:` prerequisites (e.g. `session-title` automatically enables `hya/core-agents`) unless the prerequisite was explicitly negated (`-core-agents`).
- Unknown bundle/preset tokens or misplaced `bare`/`full` fail immediately with a typed error listing valid profiles, presets, and bundle names.

**Worked examples:**

```sh
# Standalone bare core (zero built-in bundles)
hya --bundles bare --model hya/offline exec "hello"

# Workflow + TUI static presets + OpenAI provider only
hya --bundles workflow,tui,provider-openai

# Full profile minus network and multi-agent
hya --bundles full,-network,-multi-agent serve --bind 127.0.0.1:8080

# Inspect enabled built-in commands/agents/bundles via environment variable
HYA_BUILTIN_BUNDLES=workflow,tui hya workflow list
HYA_BUILTIN_BUNDLES=workflow,tui hya bundle list
```

### Runtime environment variables

| Variable | Value | Description |
| --- | --- | --- |
| `HYA_BUILTIN_BUNDLES` | `<SPEC>` | Built-in bundle selection specification using the exact same grammar as `--bundles <SPEC>`. Overridden by `--bare` or `--bundles`. |
| `HYA_PREBUILT_BUNDLES_DIR` | `<DIR>[:<DIR>...]` | Colon-separated fallback directories searched for prebuilt native bundle shared libraries (`.so`/`.dylib`) **after** fresh local Cargo build outputs (`deps/`, `<exe-dir>/`, `build/<pkg>/*/out/`) and **before** staged `.hyabundle` packages. Every candidate is verified against the running binary's lockstep `abi_digest_v2()` before registration. |
| `HYA_DEV_SKIP_MISSING_BUNDLES` | `1` \| `true` | **Dev-only opt-in** (strictly ignored when the executable lives in `<prefix>/bin/`). When enabled in a Cargo dev layout, engine native bundles that fail with `AbiError::DisabledOrMissing` are logged at `WARN` and skipped individually instead of failing startup. Default (unset) is strictly fail-closed; ABI mismatches and registration errors always fail hard. |

---

## Interactive launch (bare `hya`)

Running `hya` on an interactive terminal finds (or starts) the background daemon for `~/.local/state/hya/sessions.db`, starts the WebUI on `http://127.0.0.1:3250`, and opens the terminal UI in your current directory. Passing `hya --bare` starts the auto-launched daemon with `--bare` (zero built-in bundles, `hya-bare` default agent, standard bare tools, and zero built-in TUI bundles).

If `stdin` or `stdout` is not a terminal (for example inside a pipe or CI script), bare `hya` prints a short version and usage banner and exits `0`.

### `hya acp` (Editor integration)

```sh
hya [--db <PATH>] [--model <MODEL>] acp
```

Runs the [Agent Client Protocol (ACP v1)](../guide/editor-integration.md) JSON-RPC 2.0 server on `stdin`/`stdout` for editors like Zed, attaching to (or starting) the local database's Hya daemon (`>= 0.50.0`).

---

## Headless commands

### `hya exec`

Run a single prompt non-interactively and print the reply. Pass `-` as the prompt to read from `stdin`.

```sh
hya exec [OPTIONS] <PROMPT | ->
```

| Flag | Description |
| --- | --- |
| `--json` | Stream committed `Event` envelopes as newline-delimited JSON (JSONL) on `stdout`. |
| `--include-subagents` | With `--json` (in-process full mode), include events from spawned child and grandchild subagent sessions. |
| `--time-budget <SECS>` | Wall-clock budget in seconds; injects progress, wrap-up, and final-window notices and caps per-call `bash` waits. |

Global flags such as `--bare` and `--pure` can be placed either before or after `exec` (e.g., `hya exec --bare "fix tests"` or `hya --bare --pure exec "benchmark prompt"`).

### `hya -p` / `--prompt` (Goal mode)

```sh
hya -p "<GOAL>" [--max-iterations <N>] [--evaluator-model <MODEL>]
```

`hya/goal` claims `-p` (a `kind: prompt` CLI contribution) and adds `--max-iterations` and `--evaluator-model`. It runs iterative turns in memory through its `hya/goal:goal` driver until an independent evaluator (a `hya/goal:evaluate` hook or the tool-free verifier model) confirms `<GOAL>` is met or `--max-iterations` (default `6`) is reached. The default judge model is `goal.evaluator_model` in `~/.config/hya/bundles/hya/goal.toml`, else the worker's model.

When no enabled bundle claims `-p` (`hya --bare -p "…"` without an installed `-p` bundle, `hya --bare --pure -p "…"`, or `hya/goal` disabled in `config.toml`), `hya -p "<PROMPT>"` runs **one** headless turn, prints its transcript like `hya exec`, and exits: no iterations, no evaluator. `-p`-contributed flags (`--max-iterations`, `--evaluator-model`) require `-p`, and bare-only flags (`--port`, `--backend`, `--resume`, `--connect`, `--allow-host`) are rejected on `-p` and bundle subcommands.

### `hya loop`

```sh
hya loop --target "<OBJECTIVE>" [--until "<CMD>" | --while "<CMD>"] [--budget <N>] [--evaluator-model <PROVIDER/MODEL>]
```

Iterates toward `--target` up to `--budget` rounds (default `10`, clamped to `1..=100`; `--max-iterations` is an alias). With `--until`, stops when `<CMD>` exits `0` (continues on exit `1`); `--while` inverts that check. Any exit code other than `0` or `1` (or timeout) aborts the loop with a non-zero exit status as a broken condition.

`hya loop` is a CLI command the built-in native bundle `hya/loop` contributes (routed to its `hya/loop:loop` driver). With `--bare`, or with `hya/loop` disabled in `config.toml` (`bundles.builtin.disable: [hya/loop]`), the command does not exist (`unrecognized subcommand 'loop'`). The default judge model is `loop.evaluator_model` in `~/.config/hya/bundles/hya/loop.toml`, falling back to `goal.evaluator_model` in `~/.config/hya/bundles/hya/goal.toml` (the v1 migration target), else the worker's model.

---

## Server & Daemon commands (`hya serve`)

### Foreground server

```sh
hya serve [--bind 127.0.0.1:8080] [--db ./sessions.db] [--bare] [--allow-host <HOST>]... [--relay <URL>]
```

Serves both `/v2` HTTP/JSON+SSE+WebSocket and `hya.v2` gRPC on `--bind` (default `127.0.0.1:8080`, in-memory DB unless `--db` is given). Prints `hya server listening on <url>` on `stdout` when ready. Adding `--bare` starts the server on the empty built-in bundle set with zero `bundles/builtin/` loaded (`hya-bare` default agent, standard bare tools, and an empty built-in bundle catalog).

### Background daemon lifecycle

Uses `~/.local/state/hya/sessions.db` unless `--db <PATH>` is given:

| Command | Description |
| --- | --- |
| `hya serve start [--bare] [--json]` | Start the detached background daemon if not already running. Accepts `--bare`, `--relay`, `--relay-transport`, `--relay-ca`, `--relay-ephemeral`, `--relay-heartbeat`, and `--allow-host`. |
| `hya serve status [--json]` | Print URL, PID, version, database path, uptime, log path, and relay status (exits `1` if stopped). |
| `hya serve stop [--force] [--timeout <SECS>]` | Drain active turns and stop the daemon cleanly (default timeout `45`s; `--force` sends `SIGKILL` after timeout). |
| `hya serve restart [--bare] [--json] [--force] [--timeout <SECS>]` | Stop the running daemon and start a fresh one, preserving relay and `--allow-host` settings and restoring interrupted sessions. |

---

## Relay commands

| Command | Description |
| --- | --- |
| `hya proxy [--host 0.0.0.0] [--port 8766] [--tls-cert <PEM> --tls-key <PEM>] [--path-prefix <PATH>] [--trust-forwarded <HEADER>]` | Run the stateless, blind `hya.relay.v1` rendezvous proxy (`--max-rooms`, `--max-streams-per-room`, `--idle-timeout-secs`, `--stream-rate-bytes-per-sec`). |
| `hya relay doctor <PROXY_URL_OR_LINK> [--relay-ca <PEM>] [--timeout <SECS>] [--measure-idle] [--json]` | Probe TLS, gRPC, and WebSocket relay paths end to end and recommend a `t=` transport setting. |
| `hya bridge [<LINK>\|-] [--listen 127.0.0.1:0] [--transport auto\|grpc\|ws] [--relay-ca <PEM>] [--json] [--exit-with-stdin]` | Open a local loopback HTTP bridge to a remote backend over Noise `NKpsk0` (prints URL and `x-hya-bridge-token`). |
| `hya serve relay connect <URL> [--transport ...] [--relay-ca ...] [--ephemeral] [--json]` | Attach a running daemon to a relay and print its secret `hya://` link. |
| `hya serve relay status [--json]` | Show the running daemon's relay state, room ID, redacted link, and active stream count. |
| `hya serve relay link` | Print the full secret `hya://` link on `stdout`. |
| `hya serve relay rotate [--json]` | Generate a new pre-shared key, immediately revoking all previous links. |
| `hya serve relay disconnect [--json]` | Disconnect the running daemon from the relay. |

---

## Configuration and profiles

| Command | Output and behavior |
| --- | --- |
| `hya config schema [config\|models\|profile\|tui\|permissions] [-o\|--output PATH]` | Emit the named Draft 2020-12 JSON Schema with a trailing newline. Defaults to `config` and writes to stdout unless given an output path. |
| `hya config validate [--profile NAME] [--dir PATH] [--json]` | Check the base, profile ancestors, applicable registered Project files, active models declarations, the resolved permissions file and selected preset, and optional TUI TOML. Model checks run offline. The TUI check parses TOML and requires version 2 when declared. `--dir` selects the directory for Project lookup. JSON is `{"ok":true}` or `{"ok":false,"error":"…"}`. Failure exits nonzero. |
| `hya config show [--effective] [--profile NAME] [--json]` | Print merged configuration as pretty JSON before credential resolution. `--effective` adds per-key source annotations in text. JSON contains `effective` and a `provenance` array of `{key: string[], sources: string[]}`. Secret-bearing values are masked as `<redacted>`. Literal `{env:VAR}` references may be shown. |
| `hya config paths [--profile NAME] [--json]` | Print resolved paths and active profile. Unavailable values are `null` in JSON and omitted in text. |
| `hya profile list` | List standalone profiles in name order, one per line with an optional tab-separated description. |
| `hya profile show <name>` | Print the profile path, inheritance chain, optional description, and merged profile overrides as JSON. Use `hya config show` for redacted output. |

`config paths --json` returns `hya_home`, `config_dir`, `data_dir`,
`state_dir`, `cache_dir`, `config_file`, `models_file`, `permissions_file`,
`profiles_dir`, `active_profile`, `active_profile_file`, `auth_file`, `tui_config_file`,
`tui_state_file`, `models_registry_cache`, `models_discovered_dir`, `db_file`,
`project_root`, `project_config_file`, and `project_local_config_file`.

```sh
hya profile list
hya --profile review config validate --dir "$PWD" --json
hya config show --profile review --effective
```

The global `--config` and `--profile` flags work before or after subcommands.
See [Configuration](configuration.md) for schemas and layer precedence.

## Provider, Auth & Model commands

| Command | Description |
| --- | --- |
| `hya provider add [--name <ID>] [--base-url <URL>] [--protocol <KIND>] [--api-key <KEY>] [-y]` | Interactive or scripted wizard to add a provider and write its declaration to the active models file and fetch its models (`hya providers` is an alias). `--protocol` takes a registered `kind` label (`openai`, `anthropic`, `google`, `openai-response`, …); the prompt lists every registered kind with its description. |
| `hya provider list [--refresh]` | List configured providers, auth sources, and resolved models. |
| `hya provider logout <ID>` | Remove the provider’s saved entry from data-root `auth.json`. |
| `hya provider remove <ID> [-y]` | Remove the provider from the active models file, delete its saved credential, and clear cached models. |
| `hya login <PROVIDER> <TOKEN>` | Save a static API token in data-root `auth.json` (`0600`). `<PROVIDER>` must be a safe single-segment provider ID (no path separators, `..`, leading `.`, whitespace, or control characters). |
| `hya oauth login --provider <ID> --type <TYPE> [--browser\|--no-browser] [--loopback]` | Sign in via subscription OAuth (honors global `--bare` and `--pure`). `--type` is the registered OAuth type (`openai-codex`, `grok-build`; passing an unknown type lists registered `--type` values and any unavailable provider bundles). Each flow picks its defaults: `openai-codex` runs a device-code flow that prints the URL, and `--loopback` switches it to a cancellable async `localhost:1455` PKCE callback that opens the browser; `grok-build` opens the browser and rejects `--loopback`. `--browser` / `--no-browser` override the browser default. |
| `hya oauth status [<PROVIDER>]` | Show non-secret OAuth status and token expiry. |
| `hya models [<PROVIDER>] [--verbose] [--refresh]` | List `provider/model` entries from the resolved catalog (honors global `--bare` and `--pure`; `--refresh` updates the remote model cache locally when `--bare`/`--pure` are set, or through the running daemon otherwise; `--verbose` prints JSON metadata lines). |
| `hya agent list` | List built-in selectable agents and their roles. |

---

## Session commands

| Command | Description |
| --- | --- |
| `hya sessions [--all \| --archived] [--db <PATH>]` | List active root sessions newest-first (`--all` includes child subagent and archived sessions; `--archived` shows only archived roots). |
| `hya sessions archive <SESSION_ID> [--db <PATH>]` | Archive a root session. |
| `hya sessions unarchive <SESSION_ID> [--db <PATH>]` | Unarchive a root session. |
| `hya tail-session <SESSION_ID> [--db <PATH>]` | Dump a session's complete durable event log as JSONL. |

---

## Workflow & Bundle commands

### `hya workflow`

Contributed by the built-in ABI v2 native bundle `hya/workflow` (`bundles/builtin/workflow/`, `cli:` in its `bundle.yaml`); each subcommand calls one of the bundle's `cli_*` endpoints and prints its reply. Under `--bare`, or with `hya/workflow` disabled in `config.toml`, there is no `workflow` command: `hya` reports `unrecognized subcommand 'workflow'` and exits `2`.

`list` and `info` (`database: read`) only read `--db`: they never take its lock or go through its server; an existing database is opened read-only to find the working directory's Project, and `hya` invokes `hya/workflow`'s handler directly without starting `SessionEngine`, native services, provider libraries, or the `code-mode` subprocess, while honoring `config.toml` `bundles.builtin`. User-tier Workflows use the resolved config root, including the Workflow-only fallback described in [Environment Variables & File Paths](env-and-paths.md). Installed bundles that cannot be read and project bundles that fail to load are printed as `warning: …` lines on stderr. `use`, `run`, and `state` (`database: true`) hold the database lock or go through the server that owns `--db`; a routed `run` forwards `--revision` to the server and exits `75` with `--pure` or `--yolo`.

```sh
hya workflow list [--json]
hya workflow info <NAME> [--json]
hya [--db <DB>] workflow use <NAME> --session <SESSION_ID> [--revision <REV>]
hya [--db <DB>] workflow run [<NAME>] [--session <SESSION_ID>] [--input KEY=VALUE]... [--revision <REV>] [--json]
hya [--db <DB>] workflow state --session <SESSION_ID> [--json]
```

**Bundle API surface (`hya/workflow`):**

| Method & Scope | Path | Payload / Response |
| --- | --- | --- |
| `GET` (global) | `/v2/bundles/hya%2Fworkflow/api/workflows?directory=<abs>` | `{ "workflows": WorkflowSummary[] }` |
| `GET` (session) | `/v2/sessions/{id}/bundles/hya%2Fworkflow/state` | `WorkflowProjection` (`extensions["hya/workflow"]`) |
| `POST` (session) | `/v2/sessions/{id}/bundles/hya%2Fworkflow/command` | Body: `{ list }` \| `{ state }` \| `{ info: { name } }` \| `{ select: { name, expectedRevision? } }` \| `{ run: { name?, expectedRevision?, inputs?, run?, delivery?: "started"\|"finished" } }` |
| `POST` (global) | `/v2/bundles/hya%2Fworkflow/api/cli/list`, `…/cli/info` | `hya workflow list\|info`: body `{ "args": {…}, "cwd": "<abs>" }`, reply `{ stdout, stderr, exit_code }` |
| `POST` (session) | `/v2/sessions/{id}/bundles/hya%2Fworkflow/cli/use`, `…/cli/run`, `…/cli/state` | `hya workflow use\|run\|state`: same body and reply |

### `hya bundle`

Manage `.hyabundle` packages in `--user` scope (default, `~/.local/share/hya/bundles/registry.sqlite3`) or `--project` scope (`./.hya/bundles/`):

| Command | Description |
| --- | --- |
| `hya bundle install [--user\|--project] [-y] [--overwrite] <PACKAGE>` | Verify, self-check, and install a `.hyabundle` package. |
| `hya bundle install [--user\|--project] [-y] [--overwrite] --claude <SOURCE>` | Convert and install a Claude Code plugin directory or `<marketplace>#<entry>`. |
| `hya bundle remove [--user\|--project] [-y] <BUNDLE_ID>` | Uninstall a bundle (`uninstall` is an alias). |
| `hya bundle enable <BUNDLE_ID>` / `disable <BUNDLE_ID>` | Enable or disable a bundle across scopes without uninstalling it. |
| `hya bundle refresh` | Reload edited project bundles and bundle TOML files in the running daemon. |
| `hya bundle pack <SOURCE_DIR> <OUTPUT.hyabundle>` | Build a deterministic public `.hyabundle` archive from a bundle source directory. |
| `hya bundle verify [--user\|--project] [--overwrite] [--strict] [--protocol-smoke] <PACKAGE_OR_DIR>` | Dry-run install and self-proof checks against a `.hyabundle` archive or source directory (`--strict` checks schema/descriptors/secret hygiene; `--protocol-smoke` verifies JS JSON-RPC `initialize`/`shutdown` parity). |
| `hya bundle list [--user\|--project]` | List builtin, user, and project bundles, one row each with the columns `NAME VERSION AGENT STATE KIND SCOPE`. |
| `hya bundle info [--user\|--project] <BUNDLE_ID \| -f PACKAGE>` | Inspect bundle digests, agents, skills, tools, hooks, MCP servers, and APIs. |
| `hya bundle search [--user\|--project] <QUERY>` | Case-insensitive search across bundle, agent, and skill IDs. |
| `hya bundle schema [--user\|--project] <BUNDLE_ID \| PACKAGE>` | Show custom URI schemes (`schemas:`) declared by a bundle. |

> **Publication vs. activation:** Package publication validates the merged catalog after first-party shadowing, the complete installed `BundleCatalog`, and reserved core Agent ids before atomic generation publication. At runtime, each JavaScript activation materializes only the selected Agent's captured Tool/Hook/Skill capability closure and exact-path-matched JavaScript Extension entrypoints.

---

## Offline Migration (`hya-migration`)

The standalone `hya-migration` binary (shipped alongside `bin/hya`) performs offline v1 → v2 and Config v2 → v3 upgrades (or a single-run v1 → v2 → v3 upgrade) with automatic SHA-256 backup snapshots and byte-exact verified rollback. It covers `sessions.db`, `config.yaml` + per-bundle `bundles/<percent-encoded>/config.yml` → `config.toml` (v3) + `models.toml` (v1), `auth/*.yaml` → `$XDG_DATA_HOME/hya/auth.json` (`0600`), `tui.toml`/`tui.json` → `tui.toml` (v2) + `$XDG_STATE_HOME/hya/tui-state.json`, legacy `model_cache.db` retirement, `.hya/bundles/`, and `registry.sqlite3`. See **[Migrating from Config v2 to v3](../guide/migration-v2-to-v3.md)** and **[Migrating from Hya v1 to v2](../guide/migration-v1-to-v2.md)** for full mapping tables and backup manifest details.

```sh
hya-migration [--json] check [--db <PATH>] [--config <PATH>] [--auth-dir <DIR>] [--auth-json <PATH>] [--tui-toml <PATH>] [--tui-json <PATH>] [--tui-state <PATH>] [--model-cache-db <PATH>] [--registry <PATH>] [--bundles-dir <DIR>]...
hya-migration [--json] run [--dry-run] [--backup-dir <DIR>] [TARGET_FLAGS...]
hya-migration [--json] rollback --backup <DIR>
```

---

## Database lock & exit codes

Only **one writer** may hold a file-backed SQLite database (`<db>.runtime-owner.lock`) at a time:
- When a daemon holds `<db>` (and published `<db>.server.json`), commands like `hya --db <db> exec`, `hya workflow run`, and `hya sessions archive` automatically route through that running server over `/v2`!
- Commands with flags a running server cannot honor per-call (such as `exec --bare`, `exec --bundles`, `exec --pure`, or a second `hya serve` on the same DB) refuse cleanly with exit code **`75`**.
- Read-only commands (`hya sessions`, `hya tail-session`, and `database: read` bundle commands such as `hya workflow list|info`) never take the write lock and work anytime.

| Exit code | Meaning |
| --- | --- |
| `0` | Success (including clean daemon `SIGTERM`/`SIGINT` drain). |
| `1` | General runtime, validation, provider, or usage error. |
| `75` | Database is owned by another process (`EX_TEMPFAIL`), or flag cannot route through the running server. |
| `130` | Interrupted by `Ctrl+C` (`SIGINT`). |
| `143` | Terminated by `SIGTERM`. |

## Project trust and saved permission rules

Use `hya trust` to decide whether a checkout may contribute its local configuration,
extensions, and skills. The decision is stored by canonical directory in the active
profile's `permissions.toml`. Use `hya config paths` to find that file and
`hya config validate` to check its rules and presets.

```text
hya trust set <none|limited|all> [PATH]
hya trust <none|limited|all> [PATH]
hya trust <PATH> <none|limited|all>
hya trust show [PATH]
hya trust list [--json]
hya permissions show [--dir PATH] [--profile NAME] [--json]
hya permissions list [--json]
hya permissions add <allow|ask|deny> RULE [--project PATH]
hya permissions revoke ID_OR_RULE [--project PATH]
```

Paths default to the working directory for `trust set`, `trust show`, and
`permissions show`. Use `none` to block the Project, `limited` to open with
user-local resources, or `all` to also load repository resources. Headless
commands open undecided directories with limited trust. For an in-process run,
`hya --trust all exec "summarize this project"` applies that level for the
invocation. An explicit block takes precedence. ACP and commands routed to an
existing server use that server's trust policy and reject a client-side
`--trust` override. `hya trust show` prints the canonical path and saved
level (or `undecided`), followed by the detected repository artifacts.

For example, `hya permissions add allow 'Bash(git status)' --project .` saves a
Project rule. Rules added without `--project` are global. To revoke by text,
supply the original Project scope. A rule ID from `permissions list` identifies
its scope and bucket.

| Command | JSON output |
| --- | --- |
| `hya trust list --json` | Array of `{path: string, trust: "none" \| "limited" \| "all"}` entries for saved decisions. |
| `hya permissions list --json` | Array of `{id: string, scope: string, bucket: "allow" \| "ask" \| "deny", rule: string}` entries for global and Project rules. `scope` is `global` or a canonical root path. |
| `hya permissions show --json` | Object with `default_mode` (string), `bypass_ignores_deny` (boolean), `allow`, `ask`, `deny`, and `additional_directories` (string arrays), and effective `trust` (`none`, `limited`, or `all`). |

See the [v2 API reference](../protocol/api-reference.md) for the
`Project.GetProjectTrust`, `Project.SetProjectTrust`, and
`Interactions.ListSavedRules` and `Interactions.DeleteSavedRule` contracts.
