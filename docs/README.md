# Hya Documentation

*Agent built for the long horizon — verified at every step, modular by design, work in swarm.*

Hya is an open-source multi-agent coding runtime that runs locally in your terminal, browser, and editor, connects to any model provider you choose, and keeps your code and conversation history on your own machine.

Pick where you want to start based on what you're doing today:

---

## 1. Using Hya (For Everyone)

New to Hya, or looking up how to run a workflow, switch models, or connect from another machine? Start here.

### Get Started
- **[What is Hya?](getting-started/overview.md)** — How the terminal UI, browser WebUI, background server, and offline mode fit together.
- **[Installation](getting-started/installation.md)** — One-line install on Linux, macOS, and Windows (WSL 2), plus `hya update` and source builds.
- **[5-Minute Quickstart](getting-started/quickstart.md)** — Launch Hya, add an API key or OAuth login, edit code, approve prompts, and `/undo` changes.
- **[Common Workflows](getting-started/common-workflows.md)** — Copy-paste recipes for exploring code, fixing bugs, running on autopilot, and working remotely.

### Guides
- **[Interactive Mode (TUI & WebUI)](guide/interactive-mode.md)** — Layouts (`tui.toml` presets), `@file` & `!shell`, clipboard/browser file paste, `/undo` & `/fork`, and management screens.
- **[Editor Integration (ACP)](guide/editor-integration.md)** — Connecting Zed and other ACP v1 code editors directly to your local Hya daemon via `hya acp`.
- **[Headless & Automation](guide/headless-and-automation.md)** — Running Hya in scripts and CI with `hya exec`, `--bare`, `-p` Goal mode, and `hya loop`.
- **[Models, Providers & Auth](guide/models-and-providers.md)** — Connecting Anthropic, OpenAI, Gemini, Grok, or local models via `/key`, OAuth, or `models.toml`, with catalog discovery and model roles.
- **[Projects, Permissions & Safety](guide/projects-and-permissions.md)** — Multi-root Projects, checkout trust, permission modes, and `permissions.toml`.
- **[Context, Memory & Compaction](guide/context-and-memory.md)** — Teaching Hya project rules with `AGENTS.md` and how Hya shrinks long chats automatically at 80%.
- **[Subagents & Multi-Agent Teams](guide/subagents-and-teams.md)** — Built-in roles (`hya-main`, `hya-plan`, `hya-task`, `hya-scout`, `hya-reviewer`), `/subagents`, and vertical channels.
- **[Workflows](guide/workflows.md)** — Running multi-stage `*.hya.md` pipelines from `/workflow` or the CLI.
- **[Skills, Custom Commands & MCP](guide/skills-commands-and-mcp.md)** — Loading `SKILL.md` guides, writing `/commands`, connecting MCP tool servers, and Code Mode.
- **[Background Server & Remote Relay](guide/daemon-and-relay.md)** — Controlling `hya server` and connecting across machines over end-to-end encrypted `hya://` links.
- **[Limits and Tuning](guide/limits-and-tuning.md)** — Admission, storage and concurrency limits, diagnostics, and benchmark recipes.
- **[Migrating from Hya v1 to v2](guide/migration-v1-to-v2.md)** — Upgrading v1 SQLite databases, `config.yaml`, `tui.toml`/`tui.json`, and user bundles with `hya-migration` and SHA-256 verified rollback.
- **[Migrating from Config v2 to v3](guide/migration-v2-to-v3.md)** — Atomic offline `hya-migration run` upgrade from `config.yaml`, `auth/*.yaml`, and `tui.json` to `config.toml` v3, `models.toml`, `auth.json` (`0600`), and `tui-state.json` with SHA-256 verified rollback.

### Reference Manuals
- **[CLI Reference](reference/cli.md)** — Commands, global flags, configuration and profile inspection, migration, and exit codes.
- **[Configuration Reference](reference/configuration.md)** — Config v3 TOML, profiles, Project layers, models and bundle settings, and TUI preferences.
- **[Slash Commands & Keybindings](reference/commands-and-keybindings.md)** — Every `/command`, keyboard shortcut, and `/keybind` customization.
- **[Built-in Tools, Agents & Bundles](reference/tools-and-presets.md)** — All 8 Core `hya-bare` tools + Code Mode, built-in agents, 21 official profile packages, and `hya-extra/*` bundles.
- **[Environment Variables & File Paths](reference/env-and-paths.md)** — XDG and `HYA_HOME` roots, file locations, and environment overrides.
- **[Troubleshooting](reference/troubleshooting.md)** — Quick fixes for busy ports, daemon locks, `403` host errors, offline mode, and relay setup.

---

## 2. Extending & Integrating Hya (For Plugin & App Developers)

Customize Hya or build your own apps and scripts on top of it—without touching Hya's core Rust source code.

- **[Extending Hya: Overview](extend/overview.md)** — Decision table: `AGENTS.md` vs Skills vs Commands vs Workflows vs MCP vs `.hyabundle` vs Native ABI v3 vs TUI Extensions.
- **[Authoring Skills & Slash Commands](extend/skills-and-commands.md)** — `SKILL.md` frontmatter, discovery precedence, and `.hya/commands/*.md` argument templates.
- **[Authoring Workflows & Evaluators](extend/authoring-workflows.md)** — Writing `*.hya.md` Stage DAGs, loop verifiers, per-stage model routing, and custom Goal/Loop judges.
- **[Developing, Installing & Publishing Bundles (`.hyabundle`)](extend/bundles.md)** — Authoring static, JS/TS, and Native ABI v3 bundles, installing from registries/local files/mirrors/Git/`--claude`, and publishing to static registries.
- **[`hyabundle` Specification](extend/hyabundle-spec.md)** — Canonical `schema_version: 2` `bundle.yaml` & descriptor schemas, 21 official profile packages, `overrides: hya/bare`, loading precedence, and independent bundle releases.
- **[Open Static Registry Protocol](extend/registry-protocol.md)** — Bundle discovery, profiles, offline mirrors, and Sigstore provenance.
- **[Native Runtime ABI v3](extend/native-abi.md)** — Build and install a Rust SDK example and use the C entry, versioned RPC interfaces and batched conduits.
- **[Native ABI v3 compatibility and lifecycle](extend/native-abi-compatibility.md)** — Run binary compatibility checks, verify the wire and C contract, and track deprecations.
- **[Native ABI v2 → v3 Migration Guide](extend/native-abi-migration.md)** — Port lockstep native bundles and publish v3 artifacts to Registry v2.
- **[Historical Native ABI v2 Usage Inventory](extend/abi-v2-inventory.md)** — Official bundle and fixture dependencies, method usage, and ABI v3 migration scope.
- **[Native ABI v3 conformance kit](extend/native-v3-kit.md)** — Build a plain-C bundle and run the shared wire and ownership checks.
- **[Rust bundle SDK](extend/rust-bundle-sdk.md)** — Write a Rust bundle against the ABI v3 C boundary.
- **[Migrating Rust native bundles to ABI v3](extend/native-v2-to-v3-rust.md)** — Map v2 authoring interfaces to the SDK.
- **[Native ABI v3 batch conduits](extend/native-v3-conduits.md)** — Batch transfer, delivery classes, readiness, and slab ownership.
- **[Native ABI v3 projection reducers](extend/native-v3-reducers.md)** — Bundle-owned state, batch folds, and checkpoints.
- **[Native ABI v3 hooks and stream admission](extend/native-v3-hooks.md)** — Filtered observations, typed intercepts, and depth-reserved stream capacity.
- **[Native ABI v3 service bindings](extend/native-v3-services.md)** — Generate and use the typed host and bundle RPC bindings.
- **[Native ABI v3 tool batches](extend/native-v3-tools.md)** — Tool registrations, scheduling effects, cancellation, and conduit completions.
- **[Native ABI v3 providers and rewrites](extend/native-v3-providers-and-rewrites.md)** — Provider codecs, OAuth, scoped context rewrites, and post-write normalization.
- **[Native ABI v2 to v3 Contract Map](extend/abi-v3-contract-map.md)** — C header, protobuf dispatch, and migration destinations for v2 traits and types.
- **[Sidecar Plugins, Custom Tools & Hooks](extend/plugins-and-hooks.md)** — Writing Bun JS modules or NDJSON JSON-RPC 2.0 plugins, `host/capability` calls, and all 20 hooks.
- **[TUI Extensions (`@hya/tui-sdk` v2)](extend/tui-extensions.md)** — Building sandboxed custom UI panels, dynamic panes, slash commands, status items, renderers, and embedded transcripts.
- **[`hya.v2` Protocol Overview](protocol/README.md)** · **[`hya-sdk` Reference & Client Integration](protocol/sdk.md)** · **[Generated API Reference](protocol/api-reference.md)** · **[OpenAPI Schema](protocol/openapi.json)** — Driving Hya over `/v2` HTTP/JSON+SSE+WebSocket, gRPC, `BundleApi`, or Rust `hya-sdk`.

---

## 3. Architecture & Contributing (For Core Contributors)

Working inside the `hya` repository or exploring how the runtime is built?

- **[Architecture Overview](architecture/overview.md)** — Event-sourced truth (`Event::Extension`), `hya-bare` 3-primitive Kernel + 21 modular built-in bundles, persistent daemon, single-port `hya.v2`, and system diagrams.
- **[Repository & Crate Map](architecture/codebase-map.md)** — Workspace crates, native tool bundles, frontend packages, and where to make a change.
- **[Kernel & Context Engine](architecture/kernel-and-context.md)** · **[Event Model & Storage](architecture/events-and-storage.md)** · **[Session Engine, Subagents & Channels](architecture/engine-and-subagents.md)** · **[Providers, Tool Plane & Scoping](architecture/providers-and-tools.md)** · **[Server, Relay & Frontend Internals](architecture/server-relay-and-tui.md)** · **[Domain Glossary](architecture/glossary.md)**
- **[Native ABI v3 (ADR)](architecture/native-abi-v3.md)** — C-only boundary, in-process control RPC, batched `hya_v3_conduit_*` conduits, versioning, the ABI v2 retirement, and the replacement for every v2 mechanism.
- **[Permissions & Execution v2 (ADR)](architecture/permissions-and-execution-v2.md)** — Pure compiled permission decisions, grouped approval, scoped grants with use budgets, effect classes for parallel execution, and the single ABI `2.1.0` bump.
- **[Development & Coding Standards](contributing/development.md)** · **[Plan Template](templates/plan.md)** · **[Testing & Verification](contributing/testing.md)** · **[CI Performance & Runner Scaling](contributing/ci-performance.md)** · **[TUI Development Loop](contributing/tui-dev.md)** · **[Dev Tooling (`xtask`) & Docs Site](contributing/tooling-and-docs-site.md)** · **[Versioning & Release Guide](contributing/release.md)**
- **[Performance Bottleneck Harness](contributing/perf-harness.md)** · **[Read-in-code Baseline](contributing/perf-baselines/read-in-code-baseline.md)**
- **[Native ABI v3 Prototype Benchmark](contributing/perf-baselines/abi-v3-prototype-bench.md)** · **[Performance SLOs and Regression Gates](contributing/perf-slos.md)**
- **[Performance Bottleneck Report](contributing/perf-baselines/report.md)** · **[Whole-process Load Baseline](contributing/perf-baselines/whole-process-baseline.md)** · **[HT-19.1 Acceptance](contributing/perf-baselines/ht19-acceptance.md)**
