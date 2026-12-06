# CI Performance & Runner Scaling

Hya's GitHub Actions workflow (`.github/workflows/ci.yml`) is designed to run cleanly out of the box on free 4-vCPU `ubuntu-latest` runners while scaling seamlessly to larger ephemeral or persistent NVMe runners via repository variables—without weakening test coverage, ABI conformance checks, or `ci-gate` protection.

---

## 1. Workflow Architecture & Scope Routing

Every PR, `main` push, and manual `workflow_dispatch` starts in the lightweight `changes` job (using a blobless clone `filter: blob:none` with full commit history) and ends in the single required `ci-gate` status check:

- **Path classifier (`.github/scripts/ci_changes.py`)**: selects only affected scopes (`rust`, `frontend`, `build_bin`, `tui`, `docs`, `abi_v3`) and computes a deterministic `rust_hash` over tracked Rust build inputs (`git ls-files -s`, including `.cargo/config.toml`, `.github/workflows/ci.yml`, and `.github/actions/setup-rust`) plus build-affecting workflow env flags.
  - Pure `docs/**` and `public/**` changes (excluding embedded `public/schema/**` and generated `docs/protocol/*`) run only `docs`.
  - Pure frontend edits under `packages/**` (including dependency edits to existing `packages/{hya-tui,hya-tui-web,hya-tui-sdk}/package.json`, whose ring boundaries are checked in `changes` by `.github/scripts/check_repo_text.py`) run `frontend`, `build-bin` (cache-hit fast-path), and `tui`, skipping Rust `lint`/`test`/`e2e`.
  - Internal Rust edits under `crates/**` run `lint`, `build-bin`, `test`, `e2e`, and real-binary `tui`, skipping mock-backend `frontend` unit tests unless a cross-boundary contract or adapter seam changed.
  - Native ABI v3 changes trigger `abi-v3-matrix`, which builds only the lightweight MSRV-clean conformance crate instead of the full backend monolith.
- **In-place `build-bin` execution on `rust=true`**:
  - Compiles the workspace once with unified features (`--features xtask/codegen`) and runs offline `xtask` tests, API/ABI/matrix drift checks, MSRV `1.91.0` SDK conformance (reusing a hash-keyed `msrv-native-v3` cache when SDK/wire inputs are unchanged), workspace unit/integration tests (`nextest --profile ci`), Track P `hya-e2e` (`nextest --profile ci-e2e`), and real-binary `tui` PTY specs on the same warm runner—eliminating the 200+ MB `ci-nextest-archive` shuttle and 3 extra VM hops.
- **Prebuilt `ci-bins` cache for frontend-only PRs**:
  - `build-bin` populates `ci-bins` (`hya`, `xtask`, and the two native fixture `cdylib`s) in GitHub Actions cache keyed by `ci-bins-<os>-<arch>-<rust_hash>`.
  - When `rust=false`, `build-bin` performs a `lookup-only` check before checkout: on a cache hit it exits in seconds and standalone `tui` restores the exact prebuilt binaries directly from cache without recompiling Rust.
- **Toolchain reuse (`.github/actions/setup-rust`, `.github/actions/setup-nextest`, and `.github/actions/setup-bun`)**:
  - Reuses preinstalled toolchains whose version and components match `rust-toolchain.toml` (via `RUSTUP_TOOLCHAIN`) and skips downloading `cargo-nextest` or Bun when the expected binaries are already on `PATH` or in `$HOME/.bun/bin`.
- **Single required gate (`ci-gate`)**:
  - Passes if and only if `changes` succeeded with explicit, consistent boolean scope outputs, every downstream job matches its exact expected outcome (`success` vs `skipped`), Rust runs record a passing co-located PTY suite in `build-bin`, and frontend-only runs pass standalone `tui`.

---

## 2. Scaling to Larger or Persistent NVMe Runners (Repository Variables)

All repository variables are **optional**. When unset, the workflow runs on free GitHub-hosted `ubuntu-latest` runners with `Swatinem/rust-cache` and `actions/cache`.

Configure variables under **Settings → Secrets and variables → Actions → Variables**:

| Variable | Default | Purpose |
| --- | --- | --- |
| `CI_RUNNER` | `ubuntu-latest` | Runner label used for compute jobs (`lint`, `build-bin`, `abi-v3-matrix`, `frontend`, `tui`, `docs`). Example: `ubuntu-latest-16-cores`, `blacksmith-16vcpu-ubuntu-2404`, or a self-hosted label such as `self-hosted-nvme`. |
| `CI_GATE_RUNNER` | `ubuntu-latest` | Runner label for lightweight orchestration jobs (`changes`, `ci-gate`). Keep on `ubuntu-latest` or point to a fast warm runner to reduce queue/startup latency. |
| `CI_PERSISTENT_CACHE` | `false` | Set to `true` on **persistent NVMe self-hosted runners** that keep `~/.cargo`, `~/.rustup`, `~/.bun`, `~/.npm`, and compiler caches (such as `sccache`) on local disk across runs. Disables `Swatinem/rust-cache` and `actions/cache` tar restore/save overhead and skips destructive disk-cleanup steps. |
| `CI_CARGO_TARGET_DIR` | *(workspace `target/`)* | Base NVMe directory for per-run `CARGO_TARGET_DIR` isolation when `CI_PERSISTENT_CACHE=true` (for example `/var/cache/hya-ci/target`). Each concurrent run/job uses an isolated subdirectory (`<CI_CARGO_TARGET_DIR>/runs/<run_id>-<run_attempt>/<job>`) cleaned at job exit so concurrent PRs never collide or overwrite executables across runs. |
| `CI_RUST_WORKSPACE_CACHE` | `false` | Optional opt-in (`true`) for ephemeral runners: enables `cache-workspaces: true` in `Swatinem/rust-cache` and `CARGO_INCREMENTAL=1` so incremental workspace crate artifacts are cached across runs at the cost of larger cache archives. |
| `CI_TUI_EXP_WORKERS` | `6` | Worker count for `packages/hya-tui-web` real-PTY `tui-exp` parity specs (`HYA_TUI_EXP_WORKERS`). Raise to `8`–`12` on 16+ vCPU runners. |
| `CI_RUSTC_WRAPPER` | *(unset)* | Optional compiler cache wrapper exported as `RUSTC_WRAPPER` (for example `sccache`) when preinstalled on custom or managed runners. |

---

## 3. Recommended Runner Profiles

### Profile A: Free GitHub-Hosted `ubuntu-latest` (Default)

Leave all `CI_*` variables unset. Out-of-the-box optimizations active:
- Blobless `changes` checkout + fixed `push` scope routing.
- Reused preinstalled `1.100.1` Rust toolchain (no redundant `rustup` download).
- Lightweight ABI v3 conformance crate in `abi-v3-matrix` + non-churning release-kit cache key.
- Hash-keyed `ci-bins` cache so frontend-only PRs skip compiling Rust.
- Parallelized `frontend` typecheck/tests, split parallel `tui` PTY specs, and optimized `docs` build.
- Optimized `[profile.dev.package.*]` for `serde_json`, `libsqlite3-sys`, and `memchr`, plus fixed test stalls.

### Profile B: Managed High-vCPU Ephemeral Runners (16–32 vCPU)

For GitHub Larger Runners, Blacksmith, WarpBuild, or RunsOn:

```text
CI_RUNNER=blacksmith-16vcpu-ubuntu-2404
CI_TUI_EXP_WORKERS=10
```

Optionally set `CI_RUST_WORKSPACE_CACHE=true` if your runner provider offers high-bandwidth local/regional cache storage.

### Profile C: Persistent NVMe Self-Hosted Runner (16–32+ vCPU)

Provision a Linux x86_64 host with fast local NVMe storage, preinstall the pinned Rust toolchain (`rust-toolchain.toml`), MSRV `1.91.0`, `cargo-nextest`, `sccache`, Node `24`, and pinned Bun (`1.4.2`), then set:

```text
CI_RUNNER=self-hosted-nvme
CI_GATE_RUNNER=self-hosted-nvme
CI_PERSISTENT_CACHE=true
CI_CARGO_TARGET_DIR=/var/cache/hya-ci/target
CI_RUSTC_WRAPPER=sccache
CI_TUI_EXP_WORKERS=12
```

Each job isolates its build artifacts under `${CI_CARGO_TARGET_DIR}/runs/${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}/${GITHUB_JOB}` (and cleans that directory when the job finishes) while safely sharing `~/.cargo` registry downloads and the content-addressed `sccache` compiler cache across concurrent runs without target collisions.

> **Periodic stale-directory pruning on persistent runners:** If a runner crashes mid-job before the cleanup step runs, sweep expired entries under `${CI_CARGO_TARGET_DIR}/runs/*` on a daily cron.

---

## 4. Verification & Maintenance

When editing `.github/workflows/ci.yml` or `.github/scripts/ci_changes.py`:

```sh
python3 -m unittest discover -s .github/scripts -p 'test_*.py'
python3 .github/scripts/check_repo_text.py
bash .github/scripts/check-retired-native-abi.sh
```

See also [Testing & Verification](testing.md) and [Dev Tooling (`xtask`) & Docs Site](tooling-and-docs-site.md).
