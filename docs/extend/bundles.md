# Creating Bundles (`.hyabundle`)

A **Bundle** (`kind: Bundle`) is Hya's all-in-one package format. A single `.hyabundle` file (or project folder under `.hya/bundles/`) can ship:

- **Skills, Tools, MCP servers, and Hooks** for existing agents (*agentless Plugin role*),
- **One or more custom Agents** with scoped permissions and channel policies,
- **A compiled Workflow** with its stage agents,
- **Custom HTTP endpoints** (`apis:`), **custom permission modes** (`permission_modes:`), **URI schemes** (`schemas:`), and **TUI panels** (`tui:`).

Static bundles run zero extra processes. Executable bundles run either out-of-process **JS Bundles** (Bun / Claude sidecars over stdio NDJSON JSON-RPC 2.0) cleanly isolated from Hya's core engine, or **Native Bundles** (compiled Rust `cdylib` libraries speaking Lockstep Native ABI v2 via `crates/hya-runtime-abi`, optionally paired with `@hya/tui-sdk` v2 TUI extensions in a hybrid `native` + `tui` bundle).

For the complete normative format, all five descriptor file schemas, loading precedence, and independent CI architecture, see the **[`hyabundle` Specification](hyabundle-spec.md)**, **[Native Bundle Runtime ABI v2](native-abi.md)**, and **[ADR-0039](../adr/0039-hya-bare-and-v2-modular-architecture.md)**.

---

## 1. Your first Bundle in 60 seconds

### Single-file Agent Bundle (`bundle.hya.md`)

For a simple custom agent that uses Hya's built-in tools, you only need **one file** named `bundle.hya.md` (see [`docs/examples/bundle.hya.md`](../examples/bundle.hya.md)):

```markdown
---
kind: Bundle
schema_version: 2
identity:
  id: acme/sql-helper
  version: 1.0.0
  publisher: acme
agents:
  - id: sql-helper
    description: Reviews SQL queries and schema migrations safely.
    role: main
    resource_view:
      allow:
        - harness:tool/read
        - harness:tool/grep
        - harness:tool/glob
---
You are a PostgreSQL specialist. Inspect queries and migration files carefully, flag lock hazards or missing indexes, and explain fixes clearly.
```

Package, verify, and install it:

```sh
# Package the folder containing bundle.hya.md into a deterministic .hyabundle
hya bundle pack ./sql-helper sql-helper.hyabundle

# Dry-run verification (supports both directories and .hyabundle archives)
hya bundle verify --strict ./sql-helper
hya bundle verify --strict --protocol-smoke sql-helper.hyabundle

# Install globally (or pass --project to install into ./.hya/bundles/)
hya bundle install -y sql-helper.hyabundle

# Use it right away inside Hya with `/agent sql-helper`!
hya bundle list
```

### Multi-file Directory Bundle (`bundle.yaml`)

When packaging multiple agents, a Workflow, skills, or JS/TS extensions, use `bundle.yaml` instead of `bundle.hya.md` (a folder must contain **either** `bundle.yaml` **or** `bundle.hya.md`, never both):

```yaml
kind: Bundle
schema_version: 2
identity:
  id: acme/review-pack
  version: 1.0.0
  publisher: acme
check:
  command: ["bun", "test", "--pass-with-no-tests"]   # Optional self-test run automatically on verify/install!
  timeout_secs: 120
resources:
  skills:
    - id: review-checklist
      path: skills/review-checklist/SKILL.md
agents:
  - id: acme-reviewer
    description: Security & correctness code reviewer
    role: subagent
    prompt: prompts/reviewer.md
    model_policy:
      category: deep
      reasoning: high
    resource_view:
      allow:
        - harness:tool/read
        - harness:tool/grep
        - harness:tool/skill
        - review-checklist
```

Check out runnable source examples in [`docs/examples/`](../examples/):
- [`docs/examples/bundle.hya.md`](../examples/bundle.hya.md) — Single-file static agent
- [`docs/examples/bun-transient/`](../examples/bun-transient/) & [`docs/examples/bun-resident/`](../examples/bun-resident/) — Agent + Bun JS tool
- [`docs/examples/bun-disjoint/`](../examples/bun-disjoint/) — Multi-agent bundle selecting disjoint JS tools and hooks

---

## 2. Manifest Reference (`bundle.yaml`)

Hya v2 accepts **`schema_version: 2` only** (upgrade v1 manifests with `hya-migration run`). Unknown YAML fields are rejected (`deny_unknown_fields`), so typos are caught at package time.

| Top-level key | Purpose |
| --- | --- |
| `kind` | Required. Always `Bundle`. |
| `schema_version` | Required. Must be `2`. |
| `identity` | Required `{ id: "<publisher>/<name>", version: "<semver>", publisher: "<name>" }`. |
| `version_ref` | Optional (`hya`). Used by built-in bundles under `bundles/builtin/` to resolve `0.0.0` to `versions.toml`. |
| `namespace` | Optional tool/schema prefix (defaults to `<name>`; cannot be `mcp`, `harness`, `builtin`, or `plugin`). |
| `overrides` | Optional bundle ID whose primitives this bundle overrides (e.g. `overrides: hya/bare` on `hya/hashline`). Reserved kernel tools `todo` and `rewrite` can never be overridden. |
| `tool_plane` | Optional (`internal_public` default, or `full`). `full` requests the full Harness tool plane. The host grants it to verified official user installs and to bundles it loads from trusted built-in sources. |
| `runtime` | Optional runtime declaration `{ kind: static \| js \| native, mode?, entry?, command?, timeout_ms?, abi_version?, crate_dir?, library?, capabilities? }`. |
| `check` | Optional `{ command: [...], timeout_secs?: 1..600 }` run in an isolated `0o700` copy with bounded output capture during `verify`, `install` (only *after* interactive confirmation unless `-y` is passed), and Bundle CI. |
| `resources` | Optional `{ tools: [...], skills: [...], commands: [...], mcp: [...], hooks: [...] }` (`{ id, path, aliases?, overrides? }`). See the **[Descriptor Schemas](hyabundle-spec.md#4-standardized-descriptor-file-schemas)**. |
| `assets` | Optional list of runtime data files (`[{ id, path }]`, such as JSON Schemas, TUI sources, or config templates). |
| `agents` | Optional list of standalone Markdown agent references (`{ path: "agents/<id>.md" }`) or inline Agent definitions (`id`, `role: main \| subagent`, `description?`, `prompt?`, `model_policy?`, `resource_view?`, `advertise?`, `handoff?: model \| deterministic`, `private?`, `can_spawn?`, `hook_refs?`). |
| `workflow` | Optional `{ id, path: "workflows/*.hya.md" }` (requires `agents` to match the exact reachable closure). |
| `channels` | Optional vertical channel policy templates (`kind: unit \| parent_dm`, `participants`, `capabilities`, `scope`, `retention: team_session`). |
| `schemas` | Optional custom URI schemes (`[{ scheme, tool, writable? }]`) routed through `read`/`write` (e.g. `db://...`; native bundles may also register `UriSchemaHandler` via ABI v2). |
| `apis` | Optional custom HTTP/gRPC endpoints mounted on `hya.v2.BundleApi` and served by a `js` `process` runtime or a native ABI v2 `NativeBundleApiHandler`. |
| `permission_modes` | Optional custom session permission modes (`[{ id, title, description? }]`) backed by `permission.approve`. |
| `tui` | Optional `{ api_version: 2, entry, sdk: "2.0.0", permissions: [...] }` (may be combined with `runtime.kind: native` in hybrid bundles; see **[TUI Extensions](tui-extensions.md)**). |

---

## 3. Advanced Bundle Capabilities

### API endpoints (`apis:` / `BundleApi`)

A bundle with `runtime: { kind: js, mode: process, ... }` (or a native ABI v2 bundle registering `NativeBundleApiHandler`) can mount custom JSON endpoints on the Hya v2 server (`/v2/sessions/{session}/bundles/{bundle}/{path}` or `/v2/bundles/{bundle}/api/{path}`):

```yaml
kind: Bundle
schema_version: 2
identity: { id: acme/notes, version: 1.0.0, publisher: acme }
runtime:
  kind: js
  mode: process
  command: [bun, run, '${BUNDLE_ROOT}/notes.ts']
assets:
  - { id: notes, path: notes.ts }
  - { id: note-schema, path: schemas/note.json }   # packaged JSON Schema
apis:
  # GET /v2/sessions/{session}/bundles/acme%2Fnotes/usage
  - id: usage
    method: GET
    scope: session
    path: /usage
    description: Token usage of the session tree        # optional
  # PUT /v2/bundles/acme%2Fnotes/api/notes/{key}
  - id: put-note
    method: PUT
    scope: global
    path: /notes/{key}
    request_schema: schemas/note.json                   # optional
    response_schema: schemas/note.json                  # optional
```

### Provider kinds (`capabilities: [providers]`)

A native ABI v2 bundle can add model provider kinds. It declares `providers` in `runtime.capabilities` and pushes one `hya_provider::ProviderKindEntry` per kind in its `export_native_bundle_v2!` registration: the kind's `Protocol` (its `kind` label, request encoder and stream decoder, auth headers, optional native compaction wire, and model-list adapter) and, optionally, a `ProviderAuthFlow` for `hya oauth login --type <oauth_type>` and token refresh. The host keeps the HTTP transport, retries, the bounded model-list loop, and credential storage. A bundle that registers providers without declaring the capability fails to load. The four first-party provider bundles (`bundles/builtin/provider-*`) are the reference. Hya reads provider kinds from the enabled first-party bundles and, except under `--pure`, from the enabled installed bundles when it starts (and when `hya models`, `hya provider add`, or `hya oauth login` runs), so a newly installed or enabled provider bundle takes effect after a restart.

### Permission modes (`permission_modes:`)

Add selectable modes to `/permissions` (for example `acme/approver/careful` to auto-allow read-only shell commands while deferring everything else to the user) by pairing `permission_modes:` with a `js` `process` runtime (or native hook) that handles `hook/permission.approve`:

```yaml
kind: Bundle
schema_version: 2
identity: { id: acme/approver, version: 1.0.0, publisher: acme }
runtime:
  kind: js
  mode: process
  command: [bun, run, '${BUNDLE_ROOT}/approver.ts']
assets:
  - { id: approver, path: approver.ts }
resources:
  hooks:
    - { id: permission.approve, path: hooks/permission-approve.json }
permission_modes:
  - id: careful
    title: Careful
    description: Approve read-only shell commands; ask for everything else
```

```ts
// approver.ts — standalone JSON-RPC 2.0 permission approver
import { createInterface } from "node:readline"

const READ_ONLY = /^(git (status|diff|log)|ls|cat) /

function approve(params) {
  const { mode, action, resource } = params ?? {}
  if (mode !== "careful" || action !== "bash") return { outcome: "defer" }
  return READ_ONLY.test(`${resource?.value ?? ""} `)
    ? { outcome: "allow_once" }
    : { outcome: "defer" }
}

function reply(id, result) {
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`)
}

for await (const line of createInterface({ input: process.stdin })) {
  let message
  try {
    message = JSON.parse(line)
  } catch {
    continue
  }
  if (message.id === undefined || message.id === null) continue
  if (message.method === "initialize") {
    reply(message.id, {
      protocol_version: 1,
      plugin: { id: "approver", version: "1.0.0", kind: "bun" },
      hooks: [{ name: "permission.approve" }],
      tools: [],
    })
  } else if (message.method === "hook/permission.approve") {
    reply(message.id, approve(message.params))
  } else {
    reply(message.id, {})
  }
}
```

### User-owned Bundle configuration (`config.yml`)

Never hardcode API keys inside a bundle! Users configure an installed bundle in `~/.config/hya/bundles/<percent-encoded-id>/config.yml` (or `.hya/bundles/<dir>/config.yml` for `--project` installs). Your bundle process and MCP servers receive that path automatically via `HYA_BUNDLE_CONFIG_FILE` and `HYA_BUNDLE_CONFIG_DIR` (or `${BUNDLE_CONFIG_FILE}` in argv).

---

## 4. Importing Claude Code Plugins (`--claude`)

Have a local Claude Code plugin folder (`plugin.json` or `.claude-plugin/plugin.json`) or marketplace entry? Convert and install it directly as a native Hya bundle:

```sh
hya bundle install --claude ./my-claude-plugin
hya bundle install --claude './marketplace#code-review'
```

Hya maps `agents/*.md`, `skills/*/SKILL.md`, `commands/*.md`, `.mcp.json`, and command hooks (`PreToolUse` → `tool.execute.before`, `PostToolUse` → `tool.execute.after`, `PreCompact` → `compaction.before`, `SessionStart`/`SessionEnd`, `SubagentStart` → the `hya/multi-agent:spawn` point) into a deterministic `.hyabundle`. Unsupported Claude hook events (such as `Stop` or `UserPromptSubmit`) fail import with a clear message rather than being silently ignored.

---

## 5. Tool Plane, Packaging & Activation Contract

Keep these exact runtime invariants in mind when authoring bundles with `agents`, `resource_view`, or Bun sidecars:

- **Origin-derived tool plane:** A bundle agent sees the full Harness plane when its bundle declares `tool_plane: full` and the host grants it from trusted built-in origin or verified official provenance. See [signed installs](../reference/cli.md#hya-bundle) for the user install command. Agents in the `internal_public` plane, including all project bundle agents, see Hya's built-in public tools plus their own bundle's `resources.{tools,skills,mcp}` (and automatically receive every tool whose descriptor sets `view.inject`: today `report`, `wait`, `send`, `list_channel`, plus `task`/`archive` when `can_spawn` is non-empty; see the tool descriptor `view` field in [the bundle spec](hyabundle-spec.md), section 4.1). The clamp is not a sandbox. If `can_spawn` names a built-in agent, that child runs on its own plane.
- **Pre-prepared `.hyabundle` archives & closure:** `hya bundle pack` pre-emits `.hya-prepared.json` alongside the declared closure so runtime loading verifies raw digests and decodes prepared metadata without YAML authoring parsers. On packaging, undeclared directory files are ignored; unreferenced archive files are rejected. A compact single-file + JS layout uses `bundle.hya.md extensions/runtime.js` (see [`bun-disjoint`](../examples/bun-disjoint/) where a module exports two tools while two agents each select a different one).
- **Exact-path JS entrypoints & views:** Each selected Tool or Hook source path must exact-path match a JavaScript Extension resource in the owning bundle; only selected Tool/Hook resources determine a deduplicated deterministic entrypoint list—staged does not mean activated. Initialize checks the declarations of the loaded modules, regardless of order, while tools outside `resource_view` and hooks outside `hook_refs` are neither advertised nor dispatched (and any process Skill list is checked against the complete packaged Skill set, independently of the agent's Skill selection).
- **Self-contained activation JS:** The activation-scoped JS profile admits only self-contained selected Extension entrypoints; it does not load inert support files or discover transitive JS imports. Use external single-file bundling before packaging—activation never executes the authoring tree, and a missing relative helper import fails before ACK.
- **Sidecar hooks & JSON-RPC wire:** On an agent's `hook_refs`, `hook_refs` select Bundle-local Hook resources only (all `harness:hook/*` spellings reject; Harness host hooks stay outside Bundle metadata); supported hook IDs are exactly `event`, `tool.execute.before`, and `tool.execute.after`, and aliases do not rename hooks. Sidecars speak newline-delimited JSON-RPC 2.0 on plugin protocol version 1: `initialize` retains existing `protocol_version` and `host` fields, and the only activation-specific metadata is `{ activation_id, lifecycle }`.

---

## 6. Replaceability example: `example/mini-agents`

[`bundles/examples/mini-agents`](../../bundles/examples/mini-agents) is a
minimal multi-agent bundle. It replaces `hya/multi-agent`'s `task` tool and
child session, and it shows that a first-party bundle has no private path into
the core: the example is built only against `hya-runtime-abi` (plus
`async-trait`, `serde`, and `serde_json`) and `@hya/tui-sdk`, it is installed
as an ordinary package, and it runs under `hya --bare`, which disables every
built-in bundle, `hya/multi-agent` included. The `T2.61` Track P scenario
(`crates/hya-e2e/tests/it/p06_bundle_lifecycle_and_runtime.rs`) runs this end
to end.

### Usage

Build the library in the same Cargo invocation as `hya` (the Native ABI digest
is lockstep), point the manifest at the built library, then pack and install:

```sh
cargo build-hya -p hya-mini-agents-example
mkdir -p /tmp/mini/native && cp -r bundles/examples/mini-agents/{tools,tui} /tmp/mini/
cp target/debug/libhya_mini_agents_example.so /tmp/mini/native/
sed 's#crate_dir: native#library: native/libhya_mini_agents_example.so#' \
  bundles/examples/mini-agents/bundle.yaml > /tmp/mini/bundle.yaml
target/debug/hya bundle pack /tmp/mini /tmp/mini-agents.hyabundle
target/debug/hya bundle install -y /tmp/mini-agents.hyabundle
target/debug/hya --bare
```

In the bare session the model is offered the standard tools plus `task`. A
call such as `task({"description": "summarize README", "prompt": "Summarize README.md"})`
creates a child session of the calling session, runs the prompt there as one
turn of `hya-bare`, and returns when that turn ends. The TUI shows the call as
a card with a header line and the child's live transcript.

### Interface

| Part | Contract |
| --- | --- |
| Manifest | `identity: {id: example/mini-agents, version: 0.0.0, publisher: example}`, `runtime: {kind: native, abi_version: 2, crate_dir: native, capabilities: [tools]}`, `resources.tools: [{id: task, path: tools/task.json}]`, `tui: {api_version: 2, entry: tui/main.ts, permissions: [tui.render, tui.transcript.read, tui.transcript.embed]}`. No service, hook, state, or `requires:`. |
| Tool `task` input | `{description: string, prompt: string, agent?: string}`; `agent` defaults to `hya-bare`. Permission action `task`, resource the agent id. |
| Tool `task` behaviour | `catalog_reader().authorize_agent_run(session, caller, agent)` (the caller is the calling session's agent), then `turn_runner().spawn_session_and_run(TurnSpawnRequest { parent: Some(session), agent, title: Some(description), prompt, .. }, cancel)`. |
| Tool `task` output | `{child_session_id: string, output_text: string, error: string \| null}`: the child session, its final visible text, and the turn's error, if any. |
| TUI | `registerToolRenderer({id: "mini-task", tools: ["task"]})` renders the header `<agent> · <description>` and `{type: "transcript", sessionId: output.child_session_id}`. |

Unlike `hya/multi-agent`, the example has no supervisor, mail, batches,
archive, or background members: the call blocks until the child's turn ends.
Because Code Mode's `agent({ agent, prompt, title? })` routes through the core
`agent.run` capability (gated by any registered `ToolPermission::Task` tool
such as `task`), Code Mode scripts calling `agent({ agent: "hya-bare", prompt: "..." })`
work identically with `example/mini-agents` installed under `hya --bare` as
they do with `hya/multi-agent`.

---

## 7. Composable `hya-bare + bundles` Development Workflow

When authoring or iterating on a bundle (first-party native ABI v2 or third-party `.hyabundle`), you do **not** need to compile all 17 first-party native bundle libraries every time you rebuild `hya`.

### Introduction

`hya-bare` (`cargo build-core`) compiles only `hya-backend --bin hya` with zero native bundle `.so` dependencies. Combined with `./scripts/hya-build` and `--bundles <SPEC>` / `HYA_BUILTIN_BUNDLES`, you can compose any minimal runtime shape — from pure `hya-bare`, to `hya-bare` + your custom installed bundle, to `hya-bare` + one or two first-party bundles (such as `workflow`, `tui`, and `provider-openai`).

### Usage & worked examples

**1. Developing a third-party or project bundle against `hya-bare`:**

```sh
# Compile only the core binary (0 native .so bundles)
cargo build-core

# Pack and install your bundle, then run on bare + your bundle
./target/debug/hya bundle pack ./my-bundle /tmp/my-bundle.hyabundle
./target/debug/hya bundle install -y /tmp/my-bundle.hyabundle
./target/debug/hya --bare --model hya/offline exec "test my bundle"

# Or add zero-compile static/TUI presets (`tui` = core-agents/skills/commands + basic-tui-components)
./target/debug/hya --bundles tui
```

**2. Iterating on a first-party native bundle (e.g. `hya/workflow`):**

```sh
# Compiles ONLY hya + libhya_workflow.so (skips the other 16 native bundles)
./scripts/hya-build workflow,tui

# Run against that exact composed set (or pass --run directly to hya-build)
./target/debug/hya --bundles workflow,tui workflow list
./scripts/hya-build workflow,tui --run -- --model hya/offline exec "run workflow"
```

**3. Reusing same-ABI prebuilt libraries across worktrees:**

If another checkout built all 17 native libraries on the same ABI v2 digest, point `HYA_PREBUILT_BUNDLES_DIR` at its `target/debug` directory while compiling only the single bundle you edited locally. Fresh local Cargo outputs always win over `HYA_PREBUILT_BUNDLES_DIR`, and `dlopen` enforces `abi_digest_v2()` parity on every loaded library:

```sh
./scripts/hya-build workflow
HYA_PREBUILT_BUNDLES_DIR=/path/to/main/target/debug ./target/debug/hya --bundles full
```

### Interface summary

| Mechanism | Purpose |
| --- | --- |
| `cargo build-core` | Compiles `hya-backend --bin hya` alone (`0` native `.so`s). |
| `./scripts/hya-build <SPEC>` | Compiles `hya-backend --bin hya` plus only the native crates selected by `<SPEC>`, and prints/runs the matching `--bundles <SPEC>` invocation (`--bare`, `--all`, `--bundles`, `--profile`, `--release`, `--dry-run`, `--print-env`, `--run -- ...`). |
| `hya --bundles <SPEC>` / `HYA_BUILTIN_BUNDLES` | Composes the runtime from `bare`, `full`, bundle names/IDs, presets (`static`/`presets`, `tui`, `providers`), and negations (`-<name>`), with automatic prerequisite closure. See **[CLI Reference](../reference/cli.md#built-in-bundle-selection---bundles)**. |
| `HYA_PREBUILT_BUNDLES_DIR` | `:`-separated fallback directories for same-ABI prebuilt native libraries (checked after local Cargo outputs, before staged `.hyabundle` packages). |
| `HYA_DEV_SKIP_MISSING_BUNDLES=1` | Dev-only opt-in (ignored in installed `<prefix>/bin/` layouts) to warn and skip unbuilt native engine bundles instead of failing closed. |
