# Testing & Verification

Hya's test suite is fast when you run the right layer. **Locally, verify only the components your change touches** (plus direct dependents when you change a public API). GitHub Actions CI (`.github/workflows/ci.yml`) runs checks on demand based on changed paths (gated by a single required `ci-gate` check)—do not burn 15 minutes running `cargo test --workspace` or all terminal specs locally unless making a workspace-wide change.

---

## 1. Which tests own what?

| Tier | Where it lives | What it tests |
| --- | --- | --- |
| **Track I (In-process Rust)** | Each crate's `src/` unit tests + single `tests/it/main.rs` integration binary | Deep engine logic, `Projection` replay, SQLite locks, provider decoders, permission math, and `/v2` HTTP ↔ gRPC parity (`hya-server`). |
| **Track P (Process E2E)** | `crates/hya-e2e` (`tests/it/pNN_*.rs` + `matrix.toml`) | Real `hya` binary + scripted local `FakeLlm`: end-to-end tools, skills, MCP, subagents, `.hyabundle`, headless `exec`, and encrypted Relay tunnels. |
| **TUI In-Memory UI** | `packages/hya-tui/test/` (`testRender` + `FakeBackend`) | Layout presets, keybindings, overlays, Vim/composer, streaming cards, subagent panes, and management views (`/key`, `/project`, `/diff`, etc.) in milliseconds. |
| **TUI Real-PTY Seam (`tui-exp`)** | `packages/hya-tui-web/e2e/*.spec.ts` on Bun PTY + `@xterm/headless` | Real OS PTY, OSC 52/9/0 terminal sequences, bare `hya` launcher, daemon auto-start/restart, gRPC, Relay bridge, and confined Bun VM extensions. |

---

## 2. Running Rust component tests (Track I)

Find direct workspace dependents of a crate you changed:

```sh
cargo tree --workspace -i <crate> --depth 1 -e normal,dev --prefix none
```

Then run fmt, clippy, and tests for the touched crate(s):

```sh
cargo fmt --all --check
cargo clippy -p hya-engine -p hya-server --all-targets -- -D warnings
cargo test -p hya-engine --test it turn_loop::           # fast iteration on one module
cargo test -p hya-engine -p hya-server                   # full crate tests before finishing
```

> **Integration test binary rule:** Each crate keeps one `tests/it/main.rs` binary with submodules (`tests/it/<area>.rs`) so Cargo links one test binary per crate instead of dozens. Keep PR tests event-driven—never add `sleep`s over 1 second (heavy OS fault/soak tests carry `#[ignore = "nightly OS fault/soak"]` for `.github/workflows/nightly.yml`).

### Core tests load no first-party bundle

Bundles are not Cargo dependencies of the core ([ADR-0040](../adr/0040-context-kernel-is-the-only-core.md)), and a native bundle library loads only when Cargo built it in the same invocation as the test that loads it (the ABI digest is lockstep).

- **R0/R1 crates** (`hya-core`, `hya-tool`, `hya-tool-loader`, `hya-engine`) never load a first-party bundle library. Use `hya_core::kernel::tools::standard_registry()`, `ToolRegistry::default()`, an in-test `Tool`, or an in-crate cdylib fixture. A test of a bundle's own behaviour belongs in that bundle's crate (for example `bundles/builtin/multi-agent/native/tests`) or in Track P. These tests pass in a fresh `CARGO_TARGET_DIR` that holds no bundle library.
- **R2 crates** (`hya-app`, `hya-server`, `hya-sdk`) may load first-party libraries through the production path. Build them with `cargo build-hya` and name every bundle package in the same `cargo test` invocation:

```sh
cargo build-hya
cargo test -p hya-app -p hya-hashline -p hya-coding-extras -p hya-multi-agent -p hya-agent-channels -p hya-network -p hya-compaction -p hya-plan -p hya-goal -p hya-loop -p hya-workflow -p hya-workspace-files -p hya-session-title -p hya-provider-anthropic -p hya-provider-google -p hya-provider-openai -p hya-provider-grok -p hya-direct-shell
```

---

## 3. Running Process E2E tests (`crates/hya-e2e` — Track P)

Run Track P when touching `crates/hya-e2e` or cross-process seams (MCP, skills, subagents, bundles, Relay, headless `exec`). Build `hya` first, then run the specific `pNN_*` module:

```sh
cargo build-hya
cargo test -p hya-e2e --test it p04_subagents_and_mailbox:: -- --test-threads=4
cargo test -p hya-e2e --test it p38_relay:: -- --test-threads=4
```

### Replaceability example (`T2.61`)

`example_mini_agents_replaces_builtin_task` in `p06_bundle_lifecycle_and_runtime.rs` packs [`bundles/examples/mini-agents`](../../bundles/examples/mini-agents) with its library, installs it, and runs `hya --bare` with FakeLlm. It asserts that the model is offered exactly the bare tools plus `task`, that the child turn's answer comes back in the parent's `task` result, and that `GET /v2/sessions/{child}` names the calling session as `parent`. The example's library must come from the same Cargo invocation as `hya`:

```sh
cargo build-hya -p hya-mini-agents-example
cargo test -p hya-e2e --test it p06_bundle_lifecycle_and_runtime:: -- --test-threads=4
```

### Bundle composition matrix (`T1.27`)

`p44_v2_bare_bundles_and_migration.rs` holds one cell table, `COMPOSITION_CELLS`: bare, every first-party bundle alone, a few cross pairs (`plan` + `goal`, `hashline` + `coding-extras`, `multi-agent` + `agent-channels`, `workflow` + `multi-agent`), and full. Each row is its own `composition_*` test. A cell boots `hya serve` with `bundles.builtin.profile: bare` and `enable:` set to the row's bundles plus every bundle their manifests list under `requires:` (the full cell uses the default config), runs one `read` turn, and checks that:

- every offered tool is a core tool or is declared by an enabled bundle's manifest;
- exactly the enabled native bundles installed hooks and services (one `native_bundle` mark each in `HYA_STARTUP_TRACE_FILE`, with the hook and service ids);
- `GET /v2/bundles` lists exactly the enabled first-party bundles, all `active`, and `GET /v2/bundle-apis` serves only their endpoints;
- `GET /v2/agents` lists only the enabled bundles' agents, plus `hya-bare` exactly when `hya/core-agents` is off, and a session created without an agent runs `hya-main` with `hya/core-agents`, else `hya-bare`.

`composition_cells_cover_every_first_party_bundle` fails when a first-party bundle has no alone cell. Add the cell when you add a bundle. When an alone cell fails because the bundle needs another one, declare that bundle under `requires:` in the manifest; the cell then enables it too. Run the matrix with:

```sh
cargo build-hya
cargo test -p hya-e2e --test it p44_v2_bare_bundles_and_migration::composition -- --test-threads=4
```

If you add or rename a scenario in `crates/hya-e2e` or `matrix.toml`, validate the registry:

```sh
cargo run -p xtask -- matrix-check
```

**Honest oracle rule:** In Track P, never assert solely that `FakeLlm` received N requests or that tool-call *arguments* contained a string. Assert real outcomes: files written on disk, session tree depth (`GET /v2/sessions`), or tool **results** appearing in the follow-up `FakeLlm` request!

---

## 4. Running Frontend & TUI tests (`Bun`)

Run checks only in the package(s) you edited:

```sh
# TUI unit + @opentui/solid testRender UI suites (default tier for UI changes!)
cd packages/hya-tui && bun run typecheck && bun test

# TUI SDK & QuickJS VM tests
cd packages/hya-tui-sdk && bun run typecheck && bun test

# Bun / Claude plugin adapters
cd crates/hya-plugin-bun/adapter && bun run typecheck && bun test
cd crates/hya-plugin-claude/adapter && bun run typecheck && bun test

# WebUI host unit tests + targeted real-PTY seam spec (build hya first)
cargo build-hya -p xtask --bin xtask
cd packages/hya-tui-web
bun run typecheck && bun test ./test
bun run test:tui-exp:parity -- e2e/hya-tui-launch-daemon.spec.ts
```

### Live TUI preview in a browser (no `tmux` scraping!)

Never use `tmux` or `script` to eyeball TUI changes. Serve the TUI in the WebUI host and open the URL in a browser (or inspect `test-results/<test>/final-screen.png` from an optional `bun run test:e2e -- e2e/<spec>.ts` run):

```sh
HYA_BIN=target/debug/hya bun packages/hya-tui-web/src/main.ts --port 7681 -- \
  bun packages/hya-tui/src/main.ts --dir "$PWD"
```

---

## 5. On-demand GitHub Actions CI (`ci-gate`)

`.github/workflows/ci.yml` starts with a lightweight `changes` job (`.github/scripts/ci_changes.py`) that classifies modified files into scopes and skips unaffected jobs, followed by a single required `ci-gate` job (`main` branch ruleset):

| Change area | Jobs run |
| --- | --- |
| **`public/**` & `docs/**`** (GitHub Pages landing page + non-generated Starlight docs) | `docs` (`.github/scripts/check_web.py` fast-fail on `public/` JS/CSS/anchors + Astro tests, typecheck, assembled `dist-pages` build & link check) |
| **Pure Bun/TUI frontend** (`packages/**` excluding manifests/generated contract) | `frontend`, `build-bin`, `tui` (skips Rust `lint`, `test`, `e2e`) |
| **Pure Rust internals** (`crates/**`, `bundles/builtin/**`, etc.) | `lint`, `test`, `build-bin`, `e2e`, `tui` (keeps real backend ↔ TUI integration) |
| **Cross-boundary contracts & adapters** (`proto/hya/v2/**`, `hya-api`, `hya-proto`, `hya-runtime-abi`, `hya-server`, `hya-backend`, `hya-plugin*`, `versions.toml`, `packages/*/package.json`, `frontend-version.ts`, `operations.json`) | Full Rust + Frontend + `tui` (plus `docs` when `proto/hya/v2/**` or `docs/protocol/*` changes) |
| **Repo meta-docs** (`README.md`, `AGENTS.md`, `.agents/**`) | `changes` → `ci-gate` only |

Bundle verification runs in two additional independent workflows (see **[`hyabundle` Specification](../extend/hyabundle-spec.md#8-independent-bundle-ci-architecture)** and **[ADR-0038](../adr/0038-hyabundle-standard-and-independent-ci.md)**):

- **`.github/workflows/builtin-bundles.yml` (`builtin-bundles`):** Dedicated to `bundles/builtin/**` (static validation, per-crate native tests + `cdylib` ABI checks, JS/static matrix + JSON-RPC smoke, and bare-vs-full smoke).
- **`.github/workflows/bundles.yml` (`bundles`):** Dedicated to `bundles/extra/**` and `bundles/examples/**` (backed by `scripts/bundle-ci/` with zero dependency on Hya's core Rust/E2E/TUI suites).

Manual runs via `workflow_dispatch` accept a `scope` input (`all`, `auto`, `rust`, `frontend`, `docs`, defaulting to `all`).

When `rust=true`, `build-bin` compiles `hya`, `hya-migration`, `xtask`, the seventeen lockstep native ABI v2 bundle `cdylib`s, the two native example `cdylib`s (`hya-cli-driver-example`, `hya-mini-agents-example`), and every workspace test binary in a single `cargo nextest archive --profile ci --workspace` invocation, uploading `ci-bins` and `ci-nextest-archive`. Downstream `test`, `e2e`, and `tui` jobs fan out in parallel from those artifacts without compiling Rust again. Pure frontend runs (`rust=false`, `build_bin=true`) only build `hya` and `xtask` for `tui`.
