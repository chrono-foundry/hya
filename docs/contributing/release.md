# Versioning & Release Guide

Backend, migration tool, TUI, WebUI, and bundled adapters share **one unified release version** tracked in root [`versions.toml`](../../versions.toml). Official bundles are maintained and released independently with their own SemVer versions in [`chrono-foundry/hya-bundles`](https://github.com/chrono-foundry/hya-bundles) and distributed via [`chrono-foundry/hya-registry`](https://github.com/chrono-foundry/hya-registry).

---

## 1. Where versions live

- **`versions.toml` (`version`):** The unified aggregate release version (e.g. `"0.53.0"` or `"0.53.0-dev.1"`). Mirrored in:
  - `Cargo.toml` (`[workspace.package].version` and `crates/hya-backend/Cargo.toml`),
  - `packages/hya-tui/frontend-version.ts` (`frontendVersion`),
  - `README.md`, and
  - `# <version>` (exact first heading of `CHANGELOG.md`, **no** leading `v`).
- **`versions.toml` (`minimum_backend_version`):** Mirrored as `minimumBackendVersion` in `packages/hya-tui/frontend-version.ts`. Declares the oldest backend daemon or remote server this frontend accepts. Bump it **only** when a frontend change requires a newer `/v2` backend contract.
- **`versions.toml` (`abi_version`):** The independent Native Runtime ABI v2 SemVer, mirrored in `hya_runtime_abi::ABI_SEMVER`. The four boundary crates (`hya-proto`, `hya-provider`, `hya-runtime-abi`, and `hya-tool`) use `0.0.0` with `[package.metadata.hya] version-reference = "abi"`. CI runs `cargo run -p xtask -- check-abi` to check `abi-contract.lock` against the ABI contract, cross-boundary dependency versions and features, and pinned Rust toolchain. For an intentional change to that contract, advance `abi_version` and `ABI_SEMVER`, then run `cargo run -p xtask -- update-abi-lock` and commit the lockfile. Host releases can advance independently while the ABI stays compatible.
- **Placeholder `0.0.0` everywhere else:** All other Rust workspace crates use `0.0.0` with `[package.metadata.hya] version-reference = "hya"`, and frontend/adapter `package.json` files use `0.0.0` with `"hya": { "version-reference": "hya" }`. **`@hya/tui-sdk`** maintains its own independent SemVer version (`2.1.0` in `packages/hya-tui-sdk/package.json`).

### When to bump the version

- **Bump once** whenever a change modifies **shipped behavior** (`crates/`, `proto/`, `packages/hya-tui*`, adapters, or installer). Archive the previous `CHANGELOG.md` to `docs/changes/CHANGELOG_<old-version>.md` and write fresh notes under `# <new-version>` in `CHANGELOG.md`. Historical `docs/changes/CHANGELOG_BACKEND_*.md` and `CHANGELOG_FRONTEND_*.md` files remain untouched as archive history.
- **Do NOT bump the version or touch `CHANGELOG.md`** for documentation-only changes (`docs/`, `*.md`, code comments, `AGENTS.md`, `.plan/`), CI-only changes (`.github/`), or test-only changes that leave shipped code untouched.

---

## 2. Git Tag Rules (Strict Contract)

Releases are published exclusively by `.github/workflows/release.yml` when a canonical `v<version>` or `abi-v<abi_version>` tag is pushed. Main-branch pushes, the daily schedule, and `workflow_dispatch` refresh dependency caches.

- **Host release** (`^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`):
  - **Stable release:** `v0.53.0` → publishes a GitHub Release (`Latest`, picked up by default `install.sh` and `hya update`).
  - **Pre-release:** `v0.53.0-dev.1` or `v0.53.0-rc.1` → publishes a GitHub Pre-release (installed only when pinned with `--version v0.53.0-dev.1`).
- **Independent ABI SDK release** (`^abi-v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`). The tag must match `abi_version`. For example, `abi-v2.0.0` publishes SDK assets and ABI manifests as a non-latest GitHub Release. A prerelease suffix in the ABI version marks the release as a GitHub Pre-release.
- **Forbidden tags:** Split prefixes (`backend/*`, `frontend/*`), milestone tags (`phase*`), bare versions without `v` (`0.53.0`), and `+` build metadata are rejected by `xtask` and CI and must never exist locally or on `origin`.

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
   git tag -a v0.53.0 -m "release v0.53.0"
   git push origin v0.53.0
   ```
   For an independent ABI SDK release, push the commit containing the ABI version and lockfile first, then tag that commit:
   ```sh
   git tag -a abi-v2.0.0 -m "release ABI SDK v2.0.0"
   git push origin abi-v2.0.0
   ```
3. **What CI publishes (`.github/workflows/release.yml`):**
   - **Unified release archives:** `hya-<version>-<target>.tar.gz` for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, and `aarch64-apple-darwin`, containing `bin/hya`, `bin/hya-migration`, pinned Bun (`1.4.2`), `lib/hya/bun-adapter`, `lib/hya/claude-adapter`, `lib/hya/tui`, `lib/hya/tui-web`, and `lib/hya/tui-sdk`. *(No `.hyabundle` packages are embedded in the core archive; `scripts/hya-install.sh` installs the official `default` profile from the registry unless `--bare` or `--profile <name>` is passed.)*
   - **ABI manifests:** Both tag types publish `abi-manifest-<target>.json` for each target.
   - **Native ABI SDK & v3 Kit assets:** Every release publishes the standalone Native ABI v3 authoring kit `hya-abi-v3-kit-<abi_semver>-<target>.tar.gz` (`hya_bundle.h`, `proto/hya/native/v3/`, `conformance.c`, and the `hya-abi-v3-conformance` runner) plus its `.sigstore.json` bundle, recorded in `ABI-SDK-SHA256SUMS`. Independent ABI releases and host releases with a changed ABI also publish `hya-abi-sdk-<abi_id>-<target>.tar.gz` and its `.sigstore.json` bundle in `ABI-SDK-SHA256SUMS`. Host releases compare the ABI digest with the matching independent ABI release and the previous host release; a match skips ABI v2 SDK republication and bundle dispatch while keeping the v3 kit and Rust SDK entries in `ABI-SDK-SHA256SUMS`.
   - **Host checksums and attestations:** Host releases publish `SHA256SUMS`. CI generates GitHub build provenance attestations.
   - **Bundle repo notification:** On ABI SDK publication, `notify-bundles-abi` dispatches `hya-abi-changed` to `chrono-foundry/hya-bundles` when the dispatch token is configured, so official native bundles can rebuild against the published ABI.
   - *(The installer script itself is never attached to releases; `https://hya.ed-aisys.com/install.sh` serves `scripts/hya-install.sh` from `main`.)*

### ABI v3 Rust SDK asset

Every tagged release builds and publishes
`hya-abi-v3-sdk-<sdk_version>-<target>.tar.gz`, alongside the C kit.
The Rust archive contains a standalone workspace with `hya-bundle-sdk`
and `hya-native-v3-wire`, the toolchain file, `Cargo.lock.abi`, and an
`abi-manifest.json` object with `abi_major: 3`, string `sdk_version` and
string `target`. The SDK version comes from the `hya-bundle-sdk` package.
CI includes the archive in `ABI-SDK-SHA256SUMS` and publishes a detached
`<archive>.sigstore.json` alongside it.

```sh
cargo run --locked -p xtask -- package-abi-v3-sdk --out dist-sdk
mkdir -p /tmp/hya-v3-sdk
tar -xzf dist-sdk/hya-abi-v3-sdk-*.tar.gz -C /tmp/hya-v3-sdk
cp /tmp/hya-v3-sdk/Cargo.lock.abi /tmp/hya-v3-sdk/Cargo.lock
cargo build --locked --manifest-path /tmp/hya-v3-sdk/Cargo.toml
```

During coexistence, the legacy per-`abi_id` source SDK and
`hya-abi-changed` dispatch keep their existing publication rules. Official
bundle signatures continue to use
`release-official-bundle.yml@refs/tags/*` in `chrono-foundry/hya-bundles`.
Publish ABI v3 artifact metadata under Registry v2. Retain strict deprecated
Registry v1 catalogs during the ABI v3 transition. Retire Registry v1 in
the ABI v2 sunset release. [Registry deprecation and sunset](../extend/registry-protocol.md#registry-v1-deprecation-and-sunset).

### Retracting a bad release tag cleanly

If you ever have to retract a tag that already created a GitHub Release, **never delete only the Git ref** (which leaves an orphaned `untagged-*` draft Release on GitHub). Run:

```sh
gh release delete v0.53.0-dev.1 --cleanup-tag --yes
git tag -d v0.53.0-dev.1
git fetch --prune --prune-tags origin
```
