# ADR-0043: Bundle Distribution, Open Static Registry Protocol, Sigstore Keyless Trust, and 4-Crate ABI Boundary

Date: 2026-11-29
Status: Accepted

## Context

[ADR-0038](0038-hyabundle-standard-and-independent-ci.md), [ADR-0039](0039-hya-bare-and-v2-modular-architecture.md), and [ADR-0040](0040-context-kernel-is-the-only-core.md) separated Hya into `hya-bare` (the context-maintenance kernel) and 21 modular first-party bundles under `bundles/builtin/`, alongside 6 optional bundles under `bundles/extra/` and examples under `bundles/examples/`.

To move **all** bundles—including the 21 former builtin bundles—out of `chrono-foundry/hya` into independent repositories with independent SemVer lifecycles, five architectural gaps must be closed:

1. **No remote discovery or multi-architecture artifact routing:** `hya bundle search` only searches already-installed local bundles, and `hya bundle install` only accepts local `.hyabundle` paths or `--claude`. Native ABI v2 bundles (`cdylib`) require per-target binary routing by `(target_triple, abi_version, abi_digest)` plus a source-build fallback for long-tail architectures.
2. **ABI digest invalidation on every Hya version bump:** `abi_digest_v2()` currently hashes `hya_version::VERSION` and `hya_version::BACKEND_VERSION`, invalidating every prebuilt native `.hyabundle` on every Hya patch release even when neither the ABI boundary nor `rustc` changed. Conversely, it omits the full Cargo `TARGET` triple (`gnu` vs `musl`) and cross-boundary external crate feature fingerprints (`tokio`, `serde_json`, `indexmap`, `uuid`).
3. **Bloated and unpublishable 8-crate ABI boundary:** Native bundles currently sit across 8 boundary crates (`hya-runtime-abi`, `hya-proto`, `hya-tool`, `hya-provider`, `hya-bundle`, `hya-context`, `hya-tool-error`, `hya-version`). `hya-bundle` pulls vendored local path dependency `vendor/sevenz-rust2-0.20.2` (blocking crates.io publishing); `hya-provider` unconditionally pulls `reqwest`/`rustls`/`eventsource-stream`; `hya-version` reads `../../versions.toml`; `hya-runtime-abi/build.rs` reads `../hya-proto/src` and `../hya-bundle/src`; and `hya-tool` mixes ~3.3k LOC of host/bundle-private helpers (`output_cap/`, `process_group.rs`, `git.rs`, `literal_span.rs`, `media.rs`) into the ABI surface.
4. **Hardcoded string-ID trust model:** `grants_full_tool_plane()` trusts bundles solely via the hardcoded `FIRST_PARTY_BUNDLES` string allowlist, which is unsafe once official bundles are distributed over the network.
5. **Out-of-box installation experience:** Once `bundles/builtin/` leaves `chrono-foundry/hya`, fresh installs via `scripts/hya-install.sh` must still deliver a complete out-of-box experience while allowing `--bare` and offline mirrors.

## Decision

### 1. Consolidate the Native ABI Boundary from 8 Crates to 4 Clean Crates

External native bundle authors depend on **one** facade crate (`hya-runtime-abi`), backed by exactly **4** publishable, self-contained boundary crates:

1. **`hya-proto` (R0):** Pure wire/data models, absorbing `hya-tool-error` (`Action`, `Resource`, `PermissionError`, `ToolError`), `hya-bundle`'s 3 pure ABI data modules (`api.rs`, `cli.rs`, `model.rs`), and `hya-context/tokens.rs`. `hya-bundle` remains in R1 for host 7z archive loading and depends on `hya-proto`; `vendor/sevenz-rust2` leaves the ABI graph completely.
2. **`hya-tool` (R0):** Pure tool-plane and extension contracts (`Tool`, `ToolCtx`, `PermissionPlane`, `ProjectScope`, `HandleRouter`, `deadline`, `InteractionPlane`, `NestedToolPlane`, `PostWritePlane`, `SkillPlane`, `AgentDef`, `namespace`), absorbing `hya-context/rewrite.rs` (134 LOC) and dropping `hya-version`. Host-only or single-bundle helpers leave `hya-tool`: `process_group.rs` → `hya-core`, `output_cap/` → host `hya-core`/`hya-engine` (leaving only `ToolResultPolicy` in `hya-tool`), `git.rs` → `hya-server` / bundle-side helpers, and `literal_span.rs` + `media.rs` → `hya-core` / `hashline`.
3. **`hya-provider` (R0, `default-features = false`):** Pure provider protocol contracts (`Protocol`, `Decoder`, `ProviderKindEntry`, `ProviderAuthFlow`, `CompactWire`, `wire`, `media`, `catalog_discovery`). `http.rs` and `reqwest`/`rustls`/`eventsource-stream`/`httpdate` move behind `default = ["http-client"]`, disabled by `hya-runtime-abi`.
4. **`hya-runtime-abi` (R1):** `HostRuntime`, native extension traits, `ScopedHostRuntime`, `StateEdit`, `export_native_bundle_v2!`, `abi_digest_v2()`, and complete `pub use` re-exports of `proto`, `tool`, `provider`, and `bundle`. `hya-version` leaves the ABI boundary completely. Each surviving boundary crate emits its own self-contained `NATIVE_ABI_DIGEST` via its own `build.rs` with zero `../` cross-directory path reads.

### 2. Decouple Lockstep Native ABI v2 from Hya Release Versions

- Pin the official release Rust toolchain in root `rust-toolchain.toml`.
- Remove `hya_version::VERSION` and `hya_version::BACKEND_VERSION` from `abi_digest_v2()`.
- Hash the full Cargo `TARGET` triple (`HYA_ABI_TARGET`) and cross-boundary dependency version/feature fingerprints (`tokio`, `tokio-util`, `serde_json`, `indexmap`, `uuid`, statically forbidding `tokio/parking_lot`).
- Expose `hya abi info [--json]` reporting `{ hya_version, target, rustc, abi_version, abi_digest, abi_id }` (`abi_id = "v2-<16hex>"`), embed `native_artifact` metadata inside `.hya-prepared.json` for static pre-`dlopen` validation, and package `hya-abi-sdk-<abi_id>.tar.gz` + `Cargo.lock.abi`.
- All migrated bundles use independent SemVer versions (`version_ref: hya` is retired when `bundles/builtin/` moves out).

### 3. GitHub OIDC + Sigstore Keyless Trust (`TrustTier::Official`)

- Official bundles are built on `github-hosted` runners under the `chrono-foundry` GitHub Organization (immutable numeric Org ID **`338064108`**) through a centralized reusable workflow protected by GitHub Environment `release-bundles` and tag/workflow Rulesets, exporting per-artifact `<asset>.sigstore.json` via `actions/attest-build-provenance`.
- `hya` verifies `.sigstore.json` **offline in pure Rust** (`sigstore-verify` + `sigstore-trust-root` + `sigstore-types`, pure-Rust crypto without OpenSSL or external `cosign`/`gh` binaries), using embedded `SIGSTORE_PRODUCTION_TRUSTED_ROOT` with optional TUF refresh cached under `$XDG_CACHE_HOME/hya/sigstore/trusted_root.json` (and `HYA_SIGSTORE_TRUSTED_ROOT` override).
- `TrustTier::Official` (required for `grants_full_tool_plane()`) enforces **6 Fulcio X.509 OID assertions**:
  1. `1.3.6.1.4.1.57264.1.8` (Issuer V2) == `https://token.actions.githubusercontent.com`
  2. `1.3.6.1.4.1.57264.1.17` (Source Repository Owner ID) == `338064108`
  3. `1.3.6.1.4.1.57264.1.12` (Source Repository URI) under `https://github.com/chrono-foundry/`
  4. `1.3.6.1.4.1.57264.1.9` (Build Signer URI) matching the centralized official release workflow prefix on `refs/tags/`
  5. `1.3.6.1.4.1.57264.1.14` (Source Repository Ref) starting with `refs/tags/`
  6. `1.3.6.1.4.1.57264.1.11` (Runner Environment) == `github-hosted`
- Emergency artifact revocation uses OIDC-signed `/v1/advisories.json` listing yanked/vulnerable `(bundle_id, version, sha256)` digests.

### 4. Open Static Registry Protocol v1 & Hybrid Prebuilt + Source Fallback

- Registries serve static JSON documents (`/.well-known/hya-registry.json`, `/v1/index.json`, `/v1/bundles/<publisher>/<name>.json`, `/v1/profiles/<name>.json`, `/v1/abi/<abi_digest>.json`, `/v1/advisories.json`, optional `search_api_url`) over HTTPS (plus `http://localhost` and `file://` offline mirrors).
- Multi-registry federation is configured via `bundle-registries.json` alongside `config.toml` (defaulting to the official GitHub HTTPS registry URL `https://raw.githubusercontent.com/chrono-foundry/hya-registry/main`, replaceable with a custom domain at any time via config or `HYA_REGISTRY_URL`) and managed via `hya bundle registry add|list|remove|refresh`.
- Native bundles distribute compact per-target `.hyabundle` archives matched by `(target, abi_version, abi_digest)` first, with an explicit `--from-source` fallback that builds pinned commits against the cached `hya-abi-sdk-<abi_id>` and verifies `hya_native_abi_v2` parity.
- `hya update` performs ABI pre-flight checks and atomic bundle staging/rollback whenever `abi_digest_v2` changes.

### 5. Official `default` Distribution Profile

- The official registry publishes `/v1/profiles/default.json` (the 21 core bundles).
- `scripts/hya-install.sh` installs `hya` core and runs `hya bundle install --profile default -y` by default (supporting `--bare`, `--profile <name>`, and offline `HYA_REGISTRY_URL=file://...`).
- Runtime enable/disable and per-bundle configuration remain orthogonal in user config (`~/.config/hya/config.toml` and `~/.config/hya/profiles/default.toml`, coordinating with [ADR-0041](0041-config-v3-toml-paths-profiles-and-catalog.md)).

## Consequences

- Native bundle authors depend on a single, lightweight `hya-runtime-abi` crate free of `sevenz-rust2`, `reqwest`, `rustls`, and monorepo relative paths.
- Prebuilt native bundles survive Hya patch/minor releases whenever the ABI boundary and pinned `rustc` stay unchanged.
- Zero long-lived release signing private keys exist to lose, leak, or distribute across maintainers.
- All bundles can migrate cleanly out of `chrono-foundry/hya` without regressing out-of-box installation or offline/air-gapped operation.
