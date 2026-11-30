# Development & Coding Standards

Welcome! This guide covers what you need installed to build Hya locally and the engineering rules that keep the codebase clean and reliable.

---

## 1. Prerequisites & first build

- **Rust `1.91`+** (workspace uses Rust edition `2024`, Cargo resolver `3`)
- **Bun `1.4.2`+** (runs `packages/hya-tui`, `packages/hya-tui-web`, `packages/hya-tui-sdk`, and the Bun/Claude plugin adapters)
- **Git** (plus standard C/OpenSSL build headers on Linux: `build-essential pkg-config libssl-dev`)

Clone and build a working local `hya` binary + TUI in four commands:

```sh
git clone https://github.com/chrono-foundry/hya.git
cd hya

(cd packages/hya-tui && bun install --frozen-lockfile)
(cd packages/hya-tui-web && bun install --frozen-lockfile)
cargo build-core

# Launch your local debug build!
./target/debug/hya
```

---

## 1a. Developing against installed bundles

`cargo build-core` builds the host. With a matching ABI, install official
packages into your user registry and select those required for development.

```sh
cargo build-core
./target/debug/hya abi info --json
./target/debug/hya bundle install --profile default -y
./target/debug/hya --bundles workflow,tui,provider-openai
```

For a new ABI, generate the SDK with
`cargo run --locked -p xtask -- package-abi-sdk --out dist-sdk` and build
the bundle in its repository. See the [Native ABI guide](../extend/native-abi.md)
and [registry protocol](../extend/registry-protocol.md).

- **Core binary only (`--bare`):**
  ```sh
  cargo build-core
  ./target/debug/hya --bare --model hya/offline exec "hello"
  ```
- **Reuse prebuilt same-ABI libraries from another worktree or directory (`HYA_PREBUILT_BUNDLES_DIR`):**
  ```sh
  # Fresh local Cargo outputs in `target/debug/` still take priority;
  # unbuilt bundles fall back to the `:`-separated directories below.
  # Every loaded library still passes `hya_native_abi_v2` digest checks.
  HYA_PREBUILT_BUNDLES_DIR=/path/to/prebuilt-bundles \
    ./target/debug/hya --bundles full
  ```
- **Dev-only opt-in to skip missing native libraries (`HYA_DEV_SKIP_MISSING_BUNDLES=1`):**
  Default startup is **strictly fail-closed** when an enabled native bundle library is missing. In non-installed Cargo dev layouts (never honored when running from `<prefix>/bin/hya`), setting `HYA_DEV_SKIP_MISSING_BUNDLES=1` logs a warning and skips missing native bundles individually while still failing hard on ABI mismatches or registration errors:
  ```sh
  HYA_DEV_SKIP_MISSING_BUNDLES=1 ./target/debug/hya --model hya/offline exec "hello"
  ```
- **Dev build profiles (`[profile.dev]` vs `--profile dev-full`):**
  The workspace `[profile.dev]` uses slim debuginfo (`debug = "line-tables-only"`, `split-debuginfo = "unpacked"`, `debug = 0` for third-party dependencies and build-overrides) for fast links and small `target/` footprints while preserving full Rust backtraces. When you need full DWARF variable inspection in `gdb`/`lldb`, pass `--profile dev-full`:
  ```sh
  cargo build --profile dev-full -p hya-backend --bin hya
  ```

### Interface reference

| Surface | Contract |
| --- | --- |
| Cargo alias `cargo build-core` | `cargo build -p hya-backend --bin hya` (defined in `.cargo/config.toml`). |
| Global flag `--bundles <SPEC>` | Supported across all `hya` commands and daemon auto-start. Grammar, presets (`static`, `presets`, `tui`, `providers`), negation (`-<name>`), prerequisite closure, and precedence are specified in **[CLI Reference](../reference/cli.md#global-options)**. |
| `HYA_BUILTIN_BUNDLES` | Same `<SPEC>` grammar as `--bundles`. Precedence: `--bare` / `--bundles` > `HYA_BUILTIN_BUNDLES` > `config.toml` `bundles.builtin`. |
| `HYA_PREBUILT_BUNDLES_DIR` | `:`-separated directories searched after fresh local Cargo outputs (`deps/`, `<exe-dir>/`, `build/<pkg>/*/out/`) and before staged `.hyabundle` packages. Subject to lockstep `abi_digest_v2()` verification. |
| `HYA_DEV_SKIP_MISSING_BUNDLES` | `1` or `true` (non-installed Cargo dev layouts only; ignored in `<prefix>/bin/`). Skips `AbiError::DisabledOrMissing` per engine native bundle with a `WARN` log. |

---

## 2. Core codebase rules

1. **No panics in library crates (`unwrap_used` / `expect_used` denied):** Workspace Clippy lints forbid `.unwrap()` and `.expect()` in library code. Return typed errors (`StoreError`, `CoreError`, `ToolError`, `ProviderError`) instead of crashing the daemon. Binaries and tests may allow them locally where appropriate.
2. **Preserve single-source event sourcing:** Never invent a second mutable read model in the server or TUI that can drift from `event_log`. Append durable events in `hya-store` and fold them through `hya_proto::Projection`.
3. **Keep foundation crates lightweight:** `hya-proto` must stay free of async runtimes, SQLite, or HTTP libraries. `hya-updater` and `hya-relay` must not depend on runtime crates (`hya-engine`, `hya-app`, `hya-server`).
4. **Reuse core planes & `HostRuntime`:** Route core permissions, user prompts, skills, and URI handles through `hya-tool`'s core planes (`PermissionPlane`, `InteractionPlane`, `SkillPlane`, `HandleRouter` / `UriSchemaPlane`, and `ExtensionPlanes`), and route all native bundle storage, session, turn, model, event, and API operations exclusively through `Arc<dyn HostRuntime>` (`crates/hya-runtime-abi`). Never link `hya-store`, `sqlx`, `hya-engine`, `hya-server`, `axum`, or `tonic` inside a native `cdylib` bundle.
5. **One interactive frontend (`packages/hya-tui`):** Never add a second terminal UI or move UI rendering into `hya-server`. Both the terminal TUI and browser WebUI share `packages/hya-tui` ([ADR-0018](../adr/0018-browser-rendered-tui-test-environment.md)–[ADR-0020](../adr/0020-bundle-tui-and-webui-in-hya.md)), and core shortcuts must stay browser-safe (never bind an action *only* to `Ctrl/Cmd+W`, `T`, `N`, `L`, or `Ctrl+Tab`, which browsers intercept).

---

## 3. Multi-step task plans

For multi-step work, run `python3 scripts/new-plan.py` from the repository root to scaffold the shared **[Plan Template](../templates/plan.md)** into the next git-ignored `.plan/pN/task_plan.md` Kanban board, and consult `.agents/spec/` before editing backend layers.

---

## 4. Shipping features with documentation

Every new or changed user- or developer-facing feature ships with updated documentation in the same change:

- **User-facing behavior & workflows:** Update the matching short guide under [`docs/guide/`](../guide/interactive-mode.md) and exact flags/fields/keys in [`docs/reference/`](../reference/cli.md).
- **Bundle, Native ABI, Hook, TUI SDK, or `/v2` API changes:** Update [`docs/extend/`](../extend/overview.md) or [`docs/protocol/`](../protocol/README.md) (and run `cargo run -p xtask -- gen-api` if `proto/hya/v2/` changed).
- **Internal engine, storage, or crate boundary changes:** Update [`docs/architecture/`](../architecture/overview.md) (and add an ADR under `docs/adr/` for major architectural decisions).

Keep user guides short, plain-spoken, and focused on tasks; put exhaustive schemas and flag tables in `docs/reference/`, `docs/extend/`, or `docs/protocol/`.

---

## 5. Formatting & quick local check

Before opening a PR or committing, check formatting across the Rust workspace and run Clippy + tests **only for the crates/packages you touched** (see **[Testing & Verification](testing.md)**):

```sh
cargo fmt --all --check
cargo clippy -p <changed-crate> --all-targets -- -D warnings
cargo test -p <changed-crate>
cargo build-core
```
