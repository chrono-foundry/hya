# Versioning & Release Guide

Backend, first-party bundles, TUI, and WebUI share **one unified release version** tracked in root [`versions.toml`](../../versions.toml).

---

## 1. Where versions live

- **`versions.toml` (`version`):** The aggregate release version (e.g. `"0.48.0"` or `"0.48.0-dev.1"`). Mirrored in:
  - `Cargo.toml` (`[workspace.package].version` and `hya-backend` version),
  - `packages/hya-tui/frontend-version.ts` (`frontendVersion`),
  - `README.md`, and
  - `# <version>` (exact first line of `CHANGELOG.md`, **no** leading `v`).
- **`versions.toml` (`minimum_backend_version`):** Mirrored as `minimumBackendVersion` in `packages/hya-tui/frontend-version.ts`. Declares the oldest backend daemon or remote server this TUI accepts. Bump it **only** when a frontend change requires a newer `/v2` backend contract.
- **`versions.toml` (`abi_version`):** Independently versioned SemVer for Native Runtime ABI v2 (mirrored by `hya_runtime_abi::ABI_SEMVER` and locked in root `abi-contract.lock`). The four ABI boundary crates (`hya-proto`, `hya-provider`, `hya-runtime-abi`, `hya-tool`) use placeholder `0.0.0` with `version-reference = "abi"`. Bump `abi_version` and refresh `abi-contract.lock` (`cargo run -p xtask -- update-abi-lock`) **only** when the ABI contract, cross-boundary dependency contract, or pinned Rust toolchain intentionally changes. Ordinary `hya` releases keep `abi_version` unchanged so existing native bundles stay binary-compatible.
- **Placeholder `0.0.0` everywhere else:** All other Rust crates, frontend/adapter `package.json` files (`@hya/tui-sdk` keeps its own independent SDK version), and bundle source manifests use `0.0.0` with `version-reference = "hya"` / `version_ref: hya` (resolved automatically at package time).

### When to bump the version

- **Bump once** whenever a change modifies **shipped behavior** (`crates/`, `proto/`, `bundles/`, `packages/hya-tui*`, adapters, or installer). Archive the previous `CHANGELOG.md` to `docs/changes/CHANGELOG_<old-version>.md` and write fresh notes under `# <new-version>` in `CHANGELOG.md`.
- **Do NOT bump the version or touch `CHANGELOG.md`** for documentation-only changes (`docs/`, `*.md`, `.agents/`, `.planning/`), CI-only changes (`.github/`), or test-only changes.

---

## 2. Git Tag Rules (Strict Contract)

Releases are published exclusively by `.github/workflows/release.yml` when a canonical `v<version>` or independent `abi-v<abi_version>` tag is pushed:

- **Allowed grammar:**
  - **Host release** (`^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`):
    - **Stable release:** `v0.53.0` → publishes a GitHub Release (`Latest`, picked up by default `install.sh` and `hya update`). If the ABI is unchanged from the last published ABI release, no duplicate `hya-abi-sdk-*` archive is published and `hya-bundles` is not dispatched.
    - **Pre-release:** `v0.53.0-dev.1` or `v0.53.0-rc.1` → publishes a GitHub Pre-release (installed only when pinned with `--version v0.53.0-dev.1`).
  - **Independent ABI SDK release** (`^abi-v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`):
    - Example: `abi-v2.0.0` → publishes only `hya-abi-sdk-<abi_id>-<target>.tar.gz` (plus Sigstore signatures), `abi-manifest-<target>.json`, and `ABI-SDK-SHA256SUMS` as a non-latest GitHub Release (`make_latest: false`), and dispatches `hya-abi-changed` to `chrono-foundry/hya-bundles`.
- **Forbidden tags:** Split prefixes (`backend/*`, `frontend/*`), milestone tags (`phase*`), bare versions without `v` (`0.48.0`), and `+` build metadata are rejected by `xtask` and CI and must never exist locally or on `origin`.

---

## 3. Release Checklist

1. **Run pre-tag verification:**
   ```sh
   cargo test -p xtask -p hya-bundle -p hya-bundle-tooling
   actionlint .github/workflows/release.yml   # if installed
   bash tests/hya_install_script.sh
   cargo run -p xtask -- release-rehearsal \
     --version <semver> \
     --target "$(rustc -vV | sed -n 's/^host: //p')" \
     --no-publish
   ```
2. **Push the version + `CHANGELOG.md` commit to `main` first, then tag and push:**
   ```sh
   git push origin main
   git tag -a v0.48.0 -m "release v0.48.0"
   git push origin v0.48.0
   ```
3. **What CI publishes:** Target archives `hya-<version>-<target>.tar.gz` (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`) containing `bin/hya`, `bin/hya-migration`, the 21 first-party bundles, pinned Bun, Bun & Claude adapters, `lib/hya/code-mode`, TUI, WebUI, and TUI SDK—plus standalone `.hyabundle` assets, `SHA256SUMS`, and provenance attestations. *(The installer script itself is never attached to releases; `https://hya.ed-aisys.com/install.sh` serves `scripts/hya-install.sh` from `main`.)*

### Retracting a bad release tag cleanly

If you ever have to retract a tag that already created a GitHub Release, **never delete only the Git ref** (which leaves an orphaned `untagged-*` draft Release on GitHub). Run:

```sh
gh release delete v0.48.0-dev.1 --cleanup-tag --yes
git tag -d v0.48.0-dev.1
git fetch --prune --prune-tags origin
```
