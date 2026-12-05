# Development & Coding Standards

Welcome! This guide covers what you need installed to build Hya locally and the engineering rules that keep the codebase clean and reliable.

---

## 1. Prerequisites & first build

- **Rust `1.100.1`** (pinned in [`rust-toolchain.toml`](../../rust-toolchain.toml) with `rustfmt` and `clippy`; workspace MSRV is `1.91`, Rust edition `2024`, Cargo resolver `3`)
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

## 2. Developing against installed bundles

`cargo build-core` builds the core host binary (`target/debug/hya`). Official first-party bundles live in [`chrono-foundry/hya-bundles`](https://github.com/chrono-foundry/hya-bundles) and are installed from the static registry into your user registry (`~/.local/share/hya/bundles/registry.sqlite3`).

With a matching host ABI, install the official profile and select the subset you need:

```sh
cargo build-core
./target/debug/hya abi info --json
./target/debug/hya bundle install --profile default -y
./target/debug/hya --bundles workflow,tui,provider-openai
```

Run `cargo run -p xtask -- check-native` to verify the Native ABI v3 wire
contract. Use the Rust SDK to build native bundles.

```sh
cargo run --locked -p xtask -- package-abi-v3-sdk --out dist-sdk
```

See [Developing, Installing & Publishing Bundles](../extend/bundles.md) and
[Native Bundle Runtime ABI v3](../extend/native-abi.md).

- **Core binary only (`--bare`):**
  ```sh
  cargo build-core
  ./target/debug/hya --bare --model hya/offline exec "hello"
  ```
- **Dev build profiles (`[profile.dev]` vs `--profile dev-full`) & target pruning:**
  The workspace `[profile.dev]` builds workspace crates with `debug = "line-tables-only"` and `codegen-units = 32`, while stripping debuginfo from third-party dependencies and build scripts (`debug = 0`, with `opt-level = 2` for `sha2`, `base64`, `sevenz-rust2`, `lzma-rust2`, and the signature-verification crates). On Linux, `.cargo/config.toml` passes `-Wl,--compress-debug-sections=zlib` so `RUST_BACKTRACE=1` resolves real `file:line` frames with compressed `.debug_*` sections without needing a separate `target/dev-full/` tree. When you need full DWARF variable inspection in `gdb`/`lldb`, pass `--profile dev-full` (`debug = 2` with `split-debuginfo = "unpacked"`, keeping full DWARF in separate `.dwo` files out of linked binaries):
  ```sh
  cargo build --profile dev-full -p hya-backend --bin hya
  ```
  To reclaim stale Cargo build-hash directories, superseded workspace roots, orphaned crates, and old incremental caches under `target/` while keeping `cargo build-core`, `cargo test`, and `cargo clippy` warm, run:
  ```sh
  cargo prune-target
  ```
  For the smallest dev-only footprint (dropping `check`/`clippy` `.rmeta` units, test harnesses, non-dev profiles like `release/` and `target/<triple>/`, and trimming `incremental/` to the primary edited crates `hya_backend`, `hya`, and `xtask` while keeping `cargo build-core` and prod `.rlib`s cache-hot), run:
  ```sh
  cargo prune-target --compact
  ```
  Pass `--dry-run` to preview what would be freed, or compose `--drop-check-units`, `--drop-test-bins`, `--drop-non-dev`, `--all-profiles`, and `--keep-all-incremental` individually.

### Interface reference

| Surface | Contract |
| --- | --- |
| Cargo alias `cargo build-core` | `cargo build -p hya-backend --bin hya` (defined in `.cargo/config.toml`). |
| Cargo alias `cargo prune-target` | `cargo run -p xtask -- prune-target` (defined in `.cargo/config.toml`). Default mode sweeps orphaned crates, superseded workspace roots, stale hashes, legacy `deps/`/`.fingerprint/`, stale top-level/example artifacts, and test/fixture incremental caches while keeping `cargo build-core`, `cargo test`, and `cargo clippy` warm. Composable flags: `--dry-run`, `--all-profiles`, `--keep-hashes <N>`, `--drop-check-units`, `--drop-test-bins`, `--drop-non-dev`, `--compact` (preset enabling all three `--drop-*` flags plus primary-crate incremental trimming unless `--keep-all-incremental` / `--keep-incremental <CSV>` is set). |
| Global flag `--bundles <SPEC>` | Supported on runtime-composing `hya` commands whose `FlagCaps` allow bundle selection, and propagated to auto-started daemons. Install the official `default` profile, then select from installed bundles using names, presets (`static`/`presets`, `tui`, `providers`), and negation (`-<name>`). Use `--bare` for zero bundles. See the [CLI reference](../reference/cli.md#built-in-bundle-selection---bundles) for prerequisite closure and precedence. |
| `HYA_BUILTIN_BUNDLES` | Same `<SPEC>` grammar as `--bundles`. Precedence: `--bare` / `--bundles` > `HYA_BUILTIN_BUNDLES` > `config.toml` `bundles.builtin`. |

---

## 3. Core codebase rules

1. **No panics and complete doc comments in library crates (`unwrap_used`, `expect_used`, and `missing_docs` denied):** Workspace lints forbid `.unwrap()`, `.expect()`, and undocumented public items in library code. Return typed errors (`StoreError`, `CoreError`, `ToolError`, `ProviderError`, `HostError`) instead of crashing the daemon. Binaries and tests may allow `unwrap_used`/`expect_used` locally where appropriate.
2. **Preserve single-source event sourcing:** Never invent a second mutable read model in the server or TUI that can drift from `event_log`. Append durable events in `hya-store` and fold them through `hya_native_v3_wire::domain::Projection` (and bundle `ProjectionReducer`s).
3. **Respect ring and core/bundle boundaries:** Core crates (`crates/`) must stay free of bundle domain identifiers and outer-ring dependencies (enforced by `cargo test -p xtask` via `crates/xtask/boundary.toml`). Keep `hya_native_v3_wire::domain` free of async runtimes, SQLite, or HTTP libraries, and keep `hya-relay` free of runtime crates (`hya-engine`, `hya_backend::app`, `hya_backend::server`).
4. **Reuse core planes & `HostRuntime`:** Route core permissions, user prompts, skills, and URI handles through `hya-tool`'s core planes (`PermissionPlane`, `InteractionPlane`, `SkillPlane`, `HandleRouter` / `UriSchemaPlane`, and the optional `ToolCtx` fields), and route all native bundle storage, session, turn, model, event, and API operations through scoped v3 reverse RPCs. Never link `hya-store`, `sqlx`, `hya-engine`, `hya_backend::server`, `axum`, or `tonic` inside a native `cdylib` bundle.
5. **One interactive frontend (`packages/hya-tui`):** Never add a second terminal UI or move UI rendering into `hya_backend::server`. Both the terminal TUI and browser WebUI share `packages/hya-tui`, `packages/hya-tui-web` remains a generic PTY host, and core shortcuts must stay browser-safe (never bind a core action *only* to `Ctrl/Cmd+W`, `T`, `N`, `L`, `Tab`, or `Ctrl+Tab`, which browsers intercept).
6. **Box large async futures outside `#[async_trait]` bounds:** With the current trait solver, the where-clauses `#[async_trait]` adds to each method stop rustc from caching `Send` proofs, so it re-proves every large future per method (measured on `hya-backend` builds). Traits whose impls build large futures (`hya-tool`'s `Tool`, `HostRuntime`, `NativeHook`, `NestedTools` and the rest of its async traits, `hya-engine`'s sidecar, push-service and bundle-API traits, and `hya-provider`'s host codec and auth-flow traits) therefore return `futures::future::BoxFuture<'a, T>` with only late-bound lifetimes, and each impl boxes its body with `Box::pin(async move { ... })`; a test impl of another crate's `#[async_trait]` trait may spell out the expanded signature and box the body in an inherent fn (see `crates/hya-backend/src/engine/engine/turn.rs`). Traits with small futures may keep `#[async_trait]`.

---

## 4. Multi-step task plans

For multi-step work, run `python3 scripts/new-plan.py` from the repository root to scaffold the shared **[Plan Template](../templates/plan.md)** into the next git-ignored `.plan/pN/task_plan.md` Kanban board.

---

## 5. Shipping features with documentation

Every new or changed user- or developer-facing feature ships with updated documentation in the same atomic change, covering an introduction, usage (with a short worked example), and exact interface definitions:

- **User-facing behavior & workflows:** Update the matching short guide under [`docs/guide/`](../guide/interactive-mode.md) and exact flags/fields/keys in [`docs/reference/`](../reference/cli.md).
- **Bundle, Native ABI, Hook, TUI SDK, or `/v2` API changes:** Update [`docs/extend/`](../extend/overview.md) or [`docs/protocol/`](../protocol/README.md) (run `cargo run -p xtask -- gen-api` if `proto/hya/v2/` changed, or `gen-plugin` if plugin hook wire types changed). A new or changed config key also needs an edit of the hand-maintained schema in `public/schema/v3/`; `cargo test -p hya-backend` checks the documented samples against it.
- **Internal engine, storage, or crate boundary changes:** Update [`docs/architecture/`](../architecture/overview.md) (and [`docs/architecture/codebase-map.md`](../architecture/codebase-map.md) if crate roles or rings changed).

Keep user guides short, plain-spoken, and focused on tasks; put exhaustive schemas and flag tables in `docs/reference/`, `docs/extend/`, or `docs/protocol/`.

---

## 6. Formatting & quick local check

Before opening a PR or committing, check formatting across the Rust workspace and run Clippy + tests **only for the crates/packages you touched** (see **[Testing & Verification](testing.md)**):

```sh
cargo fmt --all --check
cargo clippy -p <changed-crate> --all-targets -- -D warnings
cargo test -p <changed-crate>
cargo build-core
```
