# Repository & Crate Map

Use this page to navigate the repository and quickly find which crate, built-in bundle, or package owns a change.

---

## Top-level directory layout

```text
hya/
├── crates/                  # Rust workspace crates (backend, kernel, runtime-abi, engine, store, server, SDK, migration, relay, xtask, e2e)
├── packages/
│   ├── hya-tui/             # Interactive Bun/OpenTUI terminal frontend (hya.v2)
│   ├── hya-tui-web/         # Real-PTY + xterm.js browser WebUI host & tui-exp / Playwright test suites
│   └── hya-tui-sdk/         # Standalone @hya/tui-sdk v2 package & QuickJS WASM / JIT extension runner
├── proto/
│   ├── hya/v2/              # Canonical hya.v2 Protobuf contract (15 services, 95 RPCs)
│   └── hya/relay/v1/        # Blind relay rendezvous Protobuf contract
├── public/                  # Static GitHub Pages root landing page (plain HTML/CSS/JS)
├── scripts/                 # Unified release installer (hya-install.sh), bundle-ci, & developer utilities
├── docs/                    # Documentation & Astro Starlight site (docs/site/)
├── CONTEXT.md               # Root domain glossary
└── versions.toml            # Single source of truth for release version & minimum_backend_version
```

---

The core checkout contains the host and test fixtures. The [official bundle
repository](https://github.com/chrono-foundry/hya-bundles) uses the published
Rust bundle SDK. The [static registry](../extend/registry-protocol.md)
publishes independent bundle releases.

## Rust workspace crates (`crates/`)

Lower-level crates never depend on `hya-backend` or frontend packages. `hya-native-v3-wire` stays dependency-light (no async runtime without its `bundle-runtime` feature); `hya-relay` does not depend on runtime crates.

| Crate | Role |
| --- | --- |
| **`hya-native-v3-wire`** | ABI v3 wire codec and the domain model (`hya_native_v3_wire::domain`), which the ABI v3 bundle SDK also ships: newtyped IDs (`SessionId`, `MessageId`, …), canonical kernel `Event` + `Event::Extension` / `Envelope`, message parts, DTOs, and the deterministic `Projection` reducer (with `Projection::extensions`). |
| **`hya-domain`** | The host's build of `crates/hya-native-v3-wire/src/domain`, compiled without the generated v3 contract so host crates need not wait for it. Host crates use `hya_domain`; values reach bundles only through the codec. |
| **`hya-version`** | Host and ABI versions from `versions.toml` plus the build target and compiler; `paths` resolves config, data, state, and cache roots (`HYA_HOME` override, XDG directories, and `HOME` fallback). |
| **`hya-api`** | Generated `proto/hya/v2` types (`prost` / `tonic` / `pbjson`), cursor helpers, and HTTP ↔ gRPC error-code table (`xtask -- gen-api`). |
| **`hya-tool`** | `Tool` trait, `ToolRegistry` (enforcing permanently reserved `todo`/`rewrite`), `PermissionPlane`, symlink-safe multi-root `ProjectScope`, `HandleRouter` (`DynamicUriHandler`), slim single-agent `ToolCtx` (with optional parent session, agent roster, and post-write planes), and the `HostRuntime` trait behind the ABI v3 host services. No bundle domain plane (`project_activity` is a `hya/coding-extras` tool over the `project_changes` host RPC). |
| **`hya-provider`** | Provider contract (`Provider`, `Protocol`, `ProviderKinds`, `ProviderAuthFlow`), router, preflight, the one HTTP+SSE transport and model-list discovery loop, OpenAI-compatible Chat, scripted `FakeProvider`, and offline `DevProvider`; the other wires (Anthropic, Gemini, OpenAI Responses/Codex, Grok Build) are provider kinds registered by `provider-*` in the official bundle repository. |
| **`hya-store`** | SQLite WAL v2 persistence (`format_version = 2`): `schema_meta`, `event_log`, `projection_snapshot`, `project`/`project_root`, generic `bundle_state` (CAS KV), generic `bundle_claim` (fenced leases), `pending_resume`, `file_blob`, and `<db>.runtime-owner.lock`. The standard runtime persists grants in `permissions.toml`. Fails fast on unmigrated v1 databases. |
| **`hya-bundle`** | Prepared catalog and `.hyabundle` reader, archive closure verification, installed bundle selection, and `overrides: hya/bare`. Verified official provenance gates the full tool plane. Its `prepare` module parses and validates `schema_version: 2` source manifests; the runtime decodes pre-prepared catalogs unless a process installs that preparer. |
| **`hya-core`** | The three-primitive `kernel` loop (`read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, plus built-in `skill`), kernel prompt builder, and 80% `Rewrite` trigger. Loads and links no bundle. |
| **`hya-engine`** | Slimmed single-agent `SessionEngine` + extension host adapters (`TurnBinding`, `CatalogScope` overlays, one `HookChain` per point, `RuntimeRegistry`, `NativeService`/`NativeHook`/`ProjectionReducer` wiring, and one kernel harness for all profiles). Uses no bundle crate; the `resource_view.deny` rule reads the known-bundle set `hya-backend` hands it. |
| **`hya-tool-loader`** | Host-side native ABI v3 loader: negotiates the C tables and revisions, scopes reverse RPCs, manages batched conduits, and registers exported tools under their manifest descriptors. |
| **`hya-bundle-trust`** | Offline Sigstore verification for artifact signatures and signed advisories. |
| **`hya-plugin`** | Out-of-process NDJSON JSON-RPC 2.0 plugin host, hook chain dispatcher, permission bridge, and `host/capability` handler; `child_io` holds the bounded NDJSON framing and child I/O task tracking shared with `mcp`, the MCP stdio, Streamable HTTP, and SSE client manager bridging `mcp__<server>__<tool>` into `hya-tool`. |
| **`hya-plugin-bun`** | Bun JS extension adapter (`adapter/`), translating high-level JS tool/hook modules onto the JSON-RPC stdio wire. Not a Rust crate. |
| **`hya-plugin-claude`** | Claude Code plugin importer (`--claude`) and runtime hook adapter (`adapter/`). Not a Rust crate; `hya-backend` decodes its emit envelope. |
| **`hya-code-mode`** | Native `code-mode__run` tool, with an `oxc_parser` AST checker that erases TypeScript in place, BM25 `searchTools()`, and an in-process QuickJS-NG sandbox via `rquickjs`. |
| **`hya-sdk`** | Typed Rust `/v2` HTTP + SSE client (`Sdk`, `Client`) and `SessionMirror` transcript + `extensions` reducer. |
| **`hya-relay`** | Standalone `hya.relay.v1` protocol, `RelayLink` parser, `Noise_NKpsk0` tunnel, stateless room `proxy`, and gRPC + WebSocket client/server bindings. |
| **`hya-backend`** | The host: library plus the unified `hya` binary (and the `hya-abi-v3-conformance` runner). Its modules are listed below. |
| **`hya-e2e`** | Process-level E2E test harness (Track P: real `hya` binary + scripted `FakeLlm`, registered in `matrix.toml`). |
| **`xtask`** | Developer CLI for `gen-api`, `gen-relay`, `gen-plugin`, `package-bundle`, `matrix-check`, and the performance gate and load driver. |

### `hya-backend` modules

| Module | Role |
| --- | --- |
| **`app`** | Runtime composition: Config v3 (`config.toml`, `models.toml`, profiles, and per-bundle TOML), OAuth/provider loading, core `code_mode` adapter (`crates/hya-backend/src/code_mode`), `HostRuntime` implementation, project bundle/plugin watchers, and server runtime shutdown orchestration. |
| **`server`** | Single-port `/v2` Axum HTTP/SSE/WS router + `V2Grpc` (`BundleApi` mounting native + JS handlers), Host allowlist guard, ephemeral session reaper, and `relay_host` connector. |
| **`bundle_tooling`** | Offline bundle tooling: the deterministic package writer, staging of untrusted packages, install/remove/enable administration and listings (`BundleManager`, which also serves the bundle routes), and the `hya bundle` CLI. |
| **`migration`** | Offline v1-to-v2 and config v2-to-v3 migration & SHA-256 rollback CLI, run when the binary is invoked as `bin/hya-migration` for `sessions.db`, `config.yaml`, `tui.toml`, `tui.json`, `.hya/bundles/`, and `registry.sqlite3` (see **[Migrating v1 to v2](../guide/migration-v1-to-v2.md)**). |
| CLI (crate root) | Global `--bare`/`--pure`, subcommand dispatch (`exec`, `-p`, `loop`, `workflow`, `serve`, `bundle` through `bundle_tooling`, `relay`, `acp`), detached daemon manager (`daemon.rs`), Bun TUI/WebUI process supervisor (`frontend.rs`), and `hya update`, which runs the embedded `scripts/hya-install.sh` (`release_install.rs`). |

---

## Crate dependency flow

```mermaid
flowchart BT
    Foundation["hya-native-v3-wire · hya-domain · hya-version · hya-api"]
    Planes["hya-tool · hya-provider · hya-store · hya-bundle"]
    Loader["hya-tool-loader · hya-bundle-trust"]
    Sidecars["hya-plugin (child_io · mcp) · hya-plugin-bun · hya-plugin-claude"]
    Kernel["hya-core (3-primitive kernel + 8 bare tools)"]
    Engine["hya-engine (SessionEngine + Extension Host)"]
    Bundles["Installed and project bundles"]
    App["hya-backend::app (Composition · HostRuntime · Code Mode)"]
    Surface["hya-backend::server · hya-sdk · hya-backend::migration · hya-relay"]
    Tooling["hya-backend::bundle_tooling (package writer · install admin · hya bundle CLI)"]
    CLI["hya-backend CLI (bin/hya)"]

    Planes --> Foundation
    Bundles --> Planes
    Sidecars --> Planes
    Loader --> Planes
    Kernel --> Planes
    Engine --> Kernel & Sidecars
    App --> Engine & Sidecars & Loader
    Surface --> Engine & Foundation
    Tooling --> App & Surface
    CLI --> App & Surface & Tooling
```

---

## "Where should my change go?"

| If you are changing... | Edit here |
| --- | --- |
| A wire `Event` / `Event::Extension`, ID type, or `Projection` folding rule | `crates/hya-native-v3-wire/src/domain` (and the v3 codec in `crates/hya-native-v3-wire/src/codec.rs`) |
| A `/v2` HTTP route, gRPC method, or error code | `proto/hya/v2/*.proto` → run `cargo run -p xtask -- gen-api` → `crates/hya-backend/src/server` |
| An LLM provider encoder/decoder or capability check | `crates/hya-backend/src/provider` (contract, transport, OpenAI-compatible) or its `provider-*` in the official bundle repository bundle |
| One of the 8 bare-mode core tools (`read`/`write`/`edit`/`bash`/`grep`/`todo`/`rewrite`/`skill`) or `Rewrite` rules | `crates/hya-backend/src/core_kernel/kernel` |
| Core Code Mode runtime | `crates/hya-backend/src/code_mode` + `crates/hya-backend/src/app/code_mode.rs` |
| Hashline file tools, LSP/formatters, project activity, web tools, plan mode, goal/loop drivers, subagents, channels (and channel templates), workflows, or compaction | `{hashline,coding-extras,network,plan,goal,loop,multi-agent,agent-channels,workflow,compaction}/native` in the official bundle repository |
| Permission rules, `ProjectScope`, `HandleRouter`, `ToolCtx`, or the `Tool` trait | `crates/hya-backend/src/tool` |
| SQLite v2 tables, migrations, locks, `bundle_state`/`bundle_claim`, or event batching | `crates/hya-backend/src/store` |
| Offline v1-to-v2 migration or SHA-256 rollback | `crates/hya-backend/src/migration` |
| `.hyabundle` `schema_version: 2` source manifest parsing or validation | `crates/hya-backend/src/bundle/prepare` |
| `hya bundle …` (pack, verify, install, remove, list), package writing, or what the server's bundle management routes do | `crates/hya-backend/src/bundle_tooling` |
| `*.hya.md` Workflow syntax or DAG compilation | `workflow/native/core` in the official bundle repository (`src/compile/`) |
| Single-agent turn loops or extension host wiring | `crates/hya-backend/src/engine` |
| Config v3 loading, per-bundle TOML, OAuth, or Project catalog refresh | `crates/hya-backend/src/app` |
| CLI flags (`--bare`, `--pure`), daemon start/stop, or bare `hya` process launch | `crates/hya-backend` |
| TUI core shell, slash commands, keybindings, or `tui.toml` | `packages/hya-tui` (and built-in TUI bundles under `*/tui/` in the official bundle repository) |
| Browser WebUI host or PTY test runner | `packages/hya-tui-web` |
| `@hya/tui-sdk` v2 extension API or QuickJS VM sandbox | `packages/hya-tui-sdk` |
