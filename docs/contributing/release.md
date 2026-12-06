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
- **`versions.toml` (`abi_version`)** tracks the Native Runtime ABI v3 version. It is exposed as `hya_version::ABI_VERSION` and in `hya abi info --json`. Run `cargo run -p xtask -- check-native` to verify the wire contract and generated bindings.
- **Placeholder `0.0.0` everywhere else:** All other Rust workspace crates use `0.0.0` with `[package.metadata.hya] version-reference = "hya"`, and frontend/adapter `package.json` files use `0.0.0` with `"hya": { "version-reference": "hya" }`. **`@hya/tui-sdk`** maintains its own independent SemVer version (`2.1.0` in `packages/hya-tui-sdk/package.json`).

### When to bump the version

- **The maintainer decides when to bump.** Feature, fix, docs, CI, and test changes do not bump the version or touch `CHANGELOG.md`; shipped changes accumulate until the maintainer asks for a release, so the project does not publish a version per change.
- **A release bumps once.** Raise the aggregate version, archive the previous `CHANGELOG.md` to `docs/changes/CHANGELOG_<old-version>.md`, and write the notes for everything since that release under `# <new-version>` in `CHANGELOG.md`. Historical `docs/changes/CHANGELOG_BACKEND_*.md` and `CHANGELOG_FRONTEND_*.md` files remain untouched as archive history.

---

## 2. Git Tag Rules (Strict Contract)

Releases are published exclusively by `.github/workflows/release.yml` when a canonical `v<version>` tag is pushed. Main-branch pushes, the daily schedule, and `workflow_dispatch` refresh dependency caches.

- **Host release** (`^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`):
  - **Stable release:** `v0.53.0` → publishes a GitHub Release (`Latest`, picked up by default `install.sh` and `hya update`).
  - **Pre-release:** `v0.53.0-dev.1` or `v0.53.0-rc.1` → publishes a GitHub Pre-release (installed only when pinned with `--version v0.53.0-dev.1`).
- **Forbidden tags:** Split prefixes (`backend/*`, `frontend/*`), milestone tags (`phase*`), bare versions without `v` (`0.53.0`), and `+` build metadata are rejected by CI and must never exist locally or on `origin`.

---

## 3. Release Checklist

1. **Run pre-tag verification:**
   ```sh
   cargo test -p xtask -p hya-backend --features xtask/codegen
   actionlint .github/workflows/release.yml   # if installed
   bash tests/hya_install_script.sh
   ```
   The tag build's metadata step rejects a release whose `Cargo.toml`, `versions.toml`, `packages/hya-tui/frontend-version.ts` (`frontendVersion`, `minimumBackendVersion`), or newest `CHANGELOG.md` heading disagree.
2. **Push the version + `CHANGELOG.md` commit to `main` first, then tag and push:**
   ```sh
   git push origin main
   git tag -a v0.53.0 -m "release v0.53.0"
   git push origin v0.53.0
   ```
3. **What CI publishes (`.github/workflows/release.yml`):**
   - **Unified release archives:** `hya-<version>-<target>.tar.xz` for `x86_64-unknown-linux-gnu` (`xz --x86 --lzma2=preset=9e,lc=4,lp=0,pb=2,nice=273,mf=bt4 -T1`), `aarch64-unknown-linux-gnu` (`xz --lzma2=preset=9e,nice=273,mf=bt4 -T1`), and `aarch64-apple-darwin` (`xz --lzma2=preset=9e,nice=273,mf=bt4 -T1`), containing `bin/hya`, `bin/hya-migration` (a hard link to `bin/hya`), `lib/hya/bun-adapter`, `lib/hya/claude-adapter`, `lib/hya/tui` (minified bundles and stripped proto definitions), `lib/hya/tui-web` (prebuilt `dist/web/`), and `lib/hya/tui-sdk`. *(Pinned Bun `1.4.2` and `@opentui/core` `0.5.12` native libraries are no longer embedded inside the archive; `scripts/hya-install.sh` provisions them with hardcoded SHA-256 verification and `hya update` reuses both offline across upgrades. No `.hyabundle` packages are embedded in the core archive; `scripts/hya-install.sh` installs the official `default` profile from the registry unless `--bare` or `--profile <name>` is passed.)*
   - **ABI manifests:** Each target publishes `abi-manifest-<target>.json` with its ABI v3 interface IDs and revisions.
   - **Native ABI v3 Kit and Rust SDK** ship as `hya-abi-v3-kit-<abi_semver>-<target>.tar.gz` and `hya-abi-v3-sdk-<sdk_version>-<target>.tar.gz`. Each archive includes a detached Sigstore proof and is recorded in `ABI-SDK-SHA256SUMS`.
   - **Host checksums and attestations:** Host releases publish `SHA256SUMS`. CI generates GitHub build provenance attestations.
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

Official bundles publish independently to Registry v2. Hya 0.56.0
(HT-19.2) deprecates Registry v1 and preserves byte-compatible responses
during the transition. Official v1 endpoints are scheduled for removal in
0.59.0. The 0.56.0 release notes include the one-time installer and bundle
upgrade steps for users on Hya 0.55.x. [Native ABI migration](../extend/native-abi-migration.md)

### Retracting a bad release tag cleanly

If you ever have to retract a tag that already created a GitHub Release, **never delete only the Git ref** (which leaves an orphaned `untagged-*` draft Release on GitHub). Run:

```sh
gh release delete v0.53.0-dev.1 --cleanup-tag --yes
git tag -d v0.53.0-dev.1
git fetch --prune --prune-tags origin
```
