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
| **Providers & auth** | `hya provider add\|list\|remove\|logout`, `hya login`, `hya oauth login\|status`, `hya models` |
| **Sessions** | `hya sessions`, `hya sessions archive\|unarchive`, `hya tail-session` |
| **Agents, Bundles & Workflows** | `hya agent list`, `hya bundle ...`, `hya workflow ...` |
| **Offline v1 → v2 Migration** | `hya-migration check`, `hya-migration run [--dry-run] [--backup-dir <DIR>]`, `hya-migration rollback --backup <DIR>` |
| **Self-update** | `hya update`, `hya update version` |

---

Enabled bundles can add their own commands (`cli:` in `bundle.yaml`, see **[`hyabundle` CLI commands](../extend/hyabundle-spec.md#cli-commands-cli)**). They appear in `hya --help` and disappear when their bundle is disabled; `hya --bare` has none from built-in bundles, `hya --pure` has none from user-installed bundles, and an enabled user-installed bundle with the same ID (or `overrides:`) cleanly shadows its non-preset first-party counterpart.

## Global options

```text
hya [OPTIONS] [COMMAND]
```

| Flag | Default | Description |
| --- | --- | --- |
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
| `--yolo` | `false` | Auto-approve every tool and command without asking. |
| `--bare` | `false` | Run with the empty built-in bundle set (`bundles.builtin` and `HYA_BUILTIN_BUNDLES` are ignored; conflicts with `--bundles`) across `hya`, `hya serve` (including `start`/`restart` and daemon auto-start), `hya exec`, `-p`, `hya loop`, `hya acp`, `hya agent list`, `hya bundle list`, `hya oauth`, `hya provider`, and `hya models`: loads zero built-in bundles (so their contributed commands, such as `hya workflow` and `hya loop`, and their provider kinds/OAuth flows do not exist), exposes the 8 standard bare tools (`read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, `skill`) plus built-in `code-mode` (without `agent()`), uses the core's minimal `hya-bare` default agent (no enabled bundle declares `default_agent`), and retains `AGENTS.md`, disk skills, MCP, and user/project bundle/plugin adapters. Combine with `--pure` (`hya exec --bare --pure`) to also skip external `AGENTS.md`, disk skills, MCP, and user/project plugins. |
| `--bundles <SPEC>` | `HYA_BUILTIN_BUNDLES` or `config.yaml` | Select which built-in first-party bundles (`bundles/builtin/`) are enabled for this run (conflicts with `--bare`). Propagates to auto-started daemons (`hya`, `hya acp`, `hya serve start\|restart`) and works across `serve`, `exec`, `-p`, `agent list`, `bundle list`, `oauth`, `provider`, `models`, and bundle-contributed CLI commands (`hya workflow`, `hya loop`). See **[Built-in bundle selection (`--bundles`)](#built-in-bundle-selection---bundles)** below for grammar, presets, and precedence. |
| `--pure` | `false` | Ignore external context (`AGENTS.md`, MCP servers, user/project bundles and their CLI/provider contributions, user/project plugins, disk skills, and `code-mode` sidecar) across runtime commands, `hya oauth`, and `hya models`. Can be combined with `--bare` or `--bundles`. |
| `--db <PATH>` | Command-dependent | SQLite database file path (`""` or `":memory:"` for in-memory on `exec` and foreground `serve`). |

### Built-in bundle selection (`--bundles`)

`--bundles <SPEC>` and `HYA_BUILTIN_BUNDLES=<SPEC>` let you compose `hya-bare` with any subset of first-party bundles without editing `config.yaml`.

**Precedence (highest to lowest):**

1. `--bare` or `--bundles <SPEC>` (mutually exclusive; passing both is a CLI error)
2. `HYA_BUILTIN_BUNDLES=<SPEC>` (when set and non-empty)
3. `config.yaml` `bundles.builtin` (defaults to `full`)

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

`hya/goal` claims `-p` (a `kind: prompt` CLI contribution) and adds `--max-iterations` and `--evaluator-model`. It runs iterative turns in memory through its `hya/goal:goal` driver until an independent evaluator (a `hya/goal:evaluate` hook or the tool-free verifier model) confirms `<GOAL>` is met or `--max-iterations` (default `6`) is reached. The default judge model is `goal.evaluator_model` in `~/.config/hya/bundles/hya%2Fgoal/config.yml`, else the worker's model.

When no enabled bundle claims `-p` (`hya --bare -p "…"` without an installed `-p` bundle, `hya --bare --pure -p "…"`, or `hya/goal` disabled in `config.yaml`), `hya -p "<PROMPT>"` runs **one** headless turn, prints its transcript like `hya exec`, and exits: no iterations, no evaluator. `-p`-contributed flags (`--max-iterations`, `--evaluator-model`) require `-p`, and bare-only flags (`--port`, `--backend`, `--resume`, `--connect`, `--allow-host`) are rejected on `-p` and bundle subcommands.

### `hya loop`

```sh
hya loop --target "<OBJECTIVE>" [--until "<CMD>" | --while "<CMD>"] [--budget <N>] [--evaluator-model <PROVIDER/MODEL>]
```

Iterates toward `--target` up to `--budget` rounds (default `10`, clamped to `1..=100`; `--max-iterations` is an alias). With `--until`, stops when `<CMD>` exits `0` (continues on exit `1`); `--while` inverts that check. Any exit code other than `0` or `1` (or timeout) aborts the loop with a non-zero exit status as a broken condition.

`hya loop` is a CLI command the built-in native bundle `hya/loop` contributes (routed to its `hya/loop:loop` driver). With `--bare`, or with `hya/loop` disabled in `config.yaml` (`bundles.builtin.disable: [hya/loop]`), the command does not exist (`unrecognized subcommand 'loop'`). The default judge model is `loop.evaluator_model` in `~/.config/hya/bundles/hya%2Floop/config.yml`, falling back to `goal.evaluator_model` in `~/.config/hya/bundles/hya%2Fgoal/config.yml` (the v1 migration target), else the worker's model.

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

## Provider, Auth & Model commands

| Command | Description |
| --- | --- |
| `hya provider add [--name <ID>] [--base-url <URL>] [--protocol <KIND>] [--api-key <KEY>] [-y]` | Interactive or scripted wizard to add a provider and fetch its models (`hya providers` is an alias). `--protocol` takes a registered `kind` label (`openai`, `anthropic`, `google`, `openai-response`, …); the prompt lists every registered kind with its description. |
| `hya provider list [--refresh]` | List configured providers, auth sources, and resolved models. |
| `hya provider logout <ID>` | Delete the saved credential file `~/.config/hya/auth/<id>.yaml`. |
| `hya provider remove <ID> [-y]` | Remove the provider from `config.yaml`, delete its saved key, and clear cached models. |
| `hya login <PROVIDER> <TOKEN>` | Save a static API token to `~/.config/hya/auth/<provider>.yaml` (`0600`). `<PROVIDER>` must be a safe single-segment provider ID (no path separators, `..`, leading `.`, whitespace, or control characters). |
| `hya oauth login --provider <ID> --type <TYPE> [--browser\|--no-browser] [--loopback]` | Sign in via subscription OAuth (honors global `--bare` and `--pure`). `--type` is the registered OAuth type (`openai-codex`, `grok-build`; passing an unknown type lists registered `--type` values and any unavailable provider bundles). Each flow picks its defaults: `openai-codex` runs a device-code flow that prints the URL, and `--loopback` switches it to a cancellable async `localhost:1455` PKCE callback that opens the browser; `grok-build` opens the browser and rejects `--loopback`. `--browser` / `--no-browser` override the browser default. |
| `hya oauth status [<PROVIDER>]` | Show non-secret OAuth status and token expiry. |
| `hya models [<PROVIDER>] [--verbose] [--refresh]` | List resolved `provider/model` entries (honors global `--bare` and `--pure`; `--refresh` updates the remote model cache locally when `--bare`/`--pure` are set, or through the running daemon otherwise; `--verbose` prints JSON metadata lines). |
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

Contributed by the built-in ABI v2 native bundle `hya/workflow` (`bundles/builtin/workflow/`, `cli:` in its `bundle.yaml`); each subcommand calls one of the bundle's `cli_*` endpoints and prints its reply. Under `--bare`, or with `hya/workflow` disabled in `config.yaml`, there is no `workflow` command: `hya` reports `unrecognized subcommand 'workflow'` and exits `2`.

`list` and `info` (`database: read`) only read `--db`: they never take its lock or go through its server; an existing database is opened read-only to find the working directory's Project, and `hya` invokes `hya/workflow`'s handler directly without starting `SessionEngine`, native services, provider libraries, or the `code-mode` subprocess, while honoring `config.yaml` `bundles.builtin`. User-tier workflows are discovered from `$HYA_CONFIG_HOME/workflows`, else `$XDG_CONFIG_HOME/hya/workflows`, else `~/.config/hya/workflows`. Installed bundles that cannot be read and project bundles that fail to load are printed as `warning: …` lines on stderr. `use`, `run`, and `state` (`database: true`) hold the database lock or go through the server that owns `--db`; a routed `run` forwards `--revision` to the server and exits `75` with `--pure` or `--yolo`.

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
| `hya bundle install [--user] [-y] [--overwrite] --sigstore <PATH> <PACKAGE>` | Verify detached official Sigstore provenance offline and install the package into the user registry. |
| `hya bundle install [--user\|--project] [-y] [--overwrite] --claude <SOURCE>` | Convert and install a Claude Code plugin directory or `<marketplace>#<entry>`. |
| `hya bundle remove [--user\|--project] [-y] <BUNDLE_ID>` | Uninstall a bundle (`uninstall` is an alias). |
| `hya bundle enable <BUNDLE_ID>` / `disable <BUNDLE_ID>` | Enable or disable a bundle across scopes without uninstalling it. |
| `hya bundle refresh` | Reload edited project bundles and `config.yml` files in the running daemon. |
| `hya bundle pack <SOURCE_DIR> <OUTPUT.hyabundle>` | Build a deterministic public `.hyabundle` archive from a bundle source directory. |
| `hya bundle verify [--user\|--project] [--overwrite] [--strict] [--protocol-smoke] <PACKAGE_OR_DIR>` | Dry-run install and self-proof checks against a `.hyabundle` archive or source directory (`--strict` checks schema/descriptors/secret hygiene; `--protocol-smoke` verifies JS JSON-RPC `initialize`/`shutdown` parity). |
| `hya bundle list [--user\|--project]` | List builtin, user, and project bundles, one row each with the columns `NAME VERSION AGENT STATE KIND SCOPE`. |
| `hya bundle info [--user\|--project] <BUNDLE_ID \| -f PACKAGE>` | Inspect bundle digests, agents, skills, tools, hooks, MCP servers, and APIs. |
| `hya bundle search [--user\|--project] <QUERY>` | Case-insensitive search across bundle, agent, and skill IDs. |
| `hya bundle schema [--user\|--project] <BUNDLE_ID \| PACKAGE>` | Show custom URI schemes (`schemas:`) declared by a bundle. |

#### Static registries

A static registry publishes searchable bundle manifests, pinned profiles, and
artifact download links. It lets you install through the same confirmation and
self-check flow as a local package. Registry installs resolve transitive
`requires` entries before installing dependents.

| Command | Contract |
| --- | --- |
| `hya bundle registry list [--json]` | List effective names and URLs. JSON output is an array of objects with string fields `name` and `url`. |
| `hya bundle registry add <NAME> <URL>` | Add or replace a named registry root. |
| `hya bundle registry remove <NAME>` | Remove a named registry. Removing `official` disables the implicit default. |
| `hya bundle registry refresh [NAME]` | Fetch or revalidate the selected index, or all configured indexes when omitted. |
| `hya bundle search <QUERY> [--remote] [--installed] [--registry <NAME>]` | Search local metadata by default. A remote selector searches index IDs, summaries, tags, and capabilities and prints `NAME VERSION RUNTIME TRUST INSTALLED REGISTRY`. Pass an empty query to list the remote catalog. `--installed` filters to installed user or project bundles. |
| `hya bundle info <TARGET> [--registry <NAME>]` | Inspect a local package or catalog entry, then look up a missing qualified ID remotely. An explicit registry selects the remote manifest and prints its v1 JSON. |
| `hya bundle install <publisher/name[@version]> [--registry <NAME>] [--user\|--project] [--overwrite] [--from-source] [--auto-toolchain] [-y]` | Resolve a bundle ID, optionally pinned to an exact SemVer, then verify and install its closure. |
| `hya bundle install --profile <NAME> [--registry <NAME>] [--user\|--project] [--overwrite] [-y]` | Resolve and install a named profile. Choose one install source from a positional target, `--profile`, or `--claude`. |
| `hya bundle install 'git:<url>[?subdir=<path>]#<ref>' [--registry <NAME>] [--auto-toolchain] [--user\|--project] [--overwrite] [-y]` | Build and install a native bundle from the Git commit resolved by the ref. |
| `hya bundle upgrade [BUNDLE_ID \| --all] [--registry <NAME>] [-y]` | Check installed user bundles for newer compatible releases and install their closures. |
| `hya bundle mirror --profile <NAME> --target <TRIPLE> [--abi-digest <HEX>] --out <DIR> [--registry <NAME>]` | Export a profile and its dependency closure from its source registry. The ABI digest defaults to the running host's digest. Use an absent or empty output directory. |

The default `official` root is
`https://raw.githubusercontent.com/chrono-foundry/hya-registry/main`.
`HYA_REGISTRY_URL` overrides this default. A saved `official` entry takes
precedence. Registry configuration lives at
`$XDG_CONFIG_HOME/hya/bundle-registries.json` (default
`$HOME/.config/hya/bundle-registries.json`). It accepts the optional Boolean
`official_disabled` and an optional `registries` array of
`{"name":"…","url":"…"}` entries. Bundle and profile lookup uses the first
matching registry, starting with `official` then configuration order. Profile
installation gives the selected profile's registry first priority for its
bundle lookups. Registry roots use HTTPS, loopback HTTP, or a local `file://`
URL. `--registry` also accepts a direct `file://` mirror URL.

Discovery uses `/.well-known/hya-registry.json` (`protocol_version: 1`). A
missing discovery document selects `/v1/index.json`,
`/v1/bundles/<publisher>/<name>.json`, `/v1/profiles/<name>.json`,
`/v1/abi/<abi_digest>.json`, and `/v1/advisories.json`. The index is cached
with its ETag under `$XDG_CACHE_HOME/hya/registry/<name>/` (default
`$HOME/.cache/hya`). Portable archives use `target: "any"`. Native archives
must match the Rust target triple, ABI version, and ABI digest. Downloads
must match the manifest's byte size and SHA-256. Official releases require
detached Sigstore proof. Published proofs are verified before installation,
and verified user-scope installs persist their provenance. Signed advisory
lists block yanked bundle IDs and archive digests. Unsigned advisory files
are accepted only for non-official local file and loopback registries.

```sh
hya bundle search --remote ""
hya bundle search plan --remote
hya bundle install --profile default -y
hya bundle mirror --profile default --target x86_64-unknown-linux-gnu --out ./offline
hya bundle install --profile default --registry "file://$PWD/offline" -y
```

### Build a native bundle from source

Use `--from-source` to allow a source build when a registry release has a
pinned recipe and no compatible prebuilt archive. A Git target always builds
from source. It accepts an HTTPS or local `file://` URL, a Git ref after
`#`, and an optional `?subdir=<path>` relative to the checkout. Put
`bundle.yaml` in that directory and specify its native library under
`runtime.library`. The Cargo manifest defaults to `Cargo.toml` alongside it,
or follows the relative `runtime.crate_dir` or registry recipe.

```sh
hya bundle install example/native@1.2.3 --from-source --auto-toolchain
hya bundle install "git:file://$PWD/my-bundle?subdir=bundles/native#v1.2.3" -y
```

Before Cargo runs, Hya prints the resolved commit, target, and exact
`rustc -V` string and asks for confirmation. Cargo build scripts can execute
code as your user. For automation, `-y` (`--yes`) supplies consent. Use
`--auto-toolchain` to install and select the pinned compiler with Rustup.
Hya checks the resolved Cargo lock against `Cargo.lock.abi` and verifies the
compiled library's exported ABI digest before installing it at local trust.

Hya caches extracted SDKs under `$XDG_CACHE_HOME/hya/abi-sdk/<digest>/` and
Cargo artifacts under `$XDG_CACHE_HOME/hya/native-build-target/<digest>/`
(default `$HOME/.cache/hya/`). Set `HYA_ABI_SDK_DIR` to an extracted SDK or
`HYA_ABI_SDK_ARCHIVE` to a local SDK archive path or `file://` URL.
The extracted directory takes precedence over the cache, which takes
precedence over the archive override and registry download.
`HYA_NATIVE_BUILD_TARGET_DIR` overrides the Cargo target directory.

Use a detached Sigstore bundle to install an official release that requests
`tool_plane: full`.

```sh
hya bundle install --sigstore plan.hyabundle.sigstore.json plan.hyabundle
hya bundle info --user hya/plan
```

`--sigstore <PATH>` takes a Sigstore bundle JSON file authenticating the
SHA-256 of the exact `.hyabundle` archive. It accepts user-scope package installs
and checks the official release policy from ADR-0042 before confirmation,
package self-checks, or registry writes. An unreadable, invalid, mismatched,
or unofficial proof aborts installation. Unsigned installs and project bundles
use the `local` tier and the `internal_public` tool plane. Reinstall the same
archive with its proof to add provenance to an existing unsigned install.

User-scope `bundle info` and install output report `trust_tier=<tier>`. The
registry stores the claimed tier (`local`, `verified`, or `official`), archive
SHA-256, detached JSON, and the signed archive for offline re-verification.
Loading checks the signature and matches the signed prepared payload against
the installed payload. Invalid stored official provenance yields `local`.
Only a verified `official` install that declares `tool_plane: full` gets that
plane. Bundles loaded from the trusted in-tree or release-prefix sources retain
their existing full-plane eligibility during the distribution transition.

> **Publication vs. activation:** Package publication validates the merged catalog after first-party shadowing, the complete installed `BundleCatalog`, and reserved core Agent ids before atomic generation publication. At runtime, each JavaScript activation materializes only the selected Agent's captured Tool/Hook/Skill capability closure and exact-path-matched JavaScript Extension entrypoints.

---

## Update Hya and synchronize native bundles

`hya update [--version <VERSION>] [--prefix <DIR>] [--force] [--registry <NAME_OR_URL>] [--from-source [-y]]`
installs the release and checks its native ABI before replacing any user
bundle. If the ABI digest is unchanged, the user bundle registry is left
untouched. When it changes, Hya stages and verifies the native replacements
for the new target and ABI, including the published archive checksum and
Sigstore proof where provided. It commits the replacements in one registry
transaction, preserving which bundles are disabled. If a replacement is
unavailable or fails verification, Hya reports the affected IDs and restores
the prior executable, runtime assets, and packaged bundles. A running daemon
is restarted after a successful binary update.

`--registry` selects a configured registry name or a `file://` mirror.
`--from-source` permits source builds for missing archives. Source builds
require consent or `-y` and an exact compiler match with the new release.

```sh
hya update --version v0.47.0 --registry "file://$PWD/offline"
```

## Offline Migration (`hya-migration`)

The standalone `hya-migration` binary (shipped alongside `bin/hya`) upgrades v1 SQLite databases (`sessions.db`), `config.yaml`, `tui.toml`/`tui.json`, `.hya/bundles/`, and `registry.sqlite3` to Hya v2 with automatic SHA-256 backup snapshots and verified rollback. See **[Migrating from Hya v1 to v2](../guide/migration-v1-to-v2.md)** for full target flags, backup manifest format, and mapping tables.

```sh
hya-migration [--json] check [--db <PATH>] [--config <PATH>] [--tui-toml <PATH>] [--tui-json <PATH>] [--registry <PATH>] [--bundles-dir <DIR>]...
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
