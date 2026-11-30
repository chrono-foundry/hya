# 0.53.1

## Features

- **Decoupled Native Runtime ABI v2 versioning (`abi_version = "2.0.0"`):**
  - Native ABI contract now iterates independently of `hya` host releases via `versions.toml` (`abi_version`), `hya_runtime_abi::ABI_SEMVER`, and `abi-contract.lock`.
  - Four ABI boundary crates (`hya-proto`, `hya-provider`, `hya-runtime-abi`, `hya-tool`) carry `version-reference = "abi"` and expose a target-independent `abi_contract_digest_v2()` alongside `abi_digest_v2()`.
  - `hya abi info --json` now reports `abi_semver` and `abi_contract_digest`; `hya-abi-sdk-<abi_id>-<target>.tar.gz` omits `hya_version` from its embedded `abi-manifest.json` so SDK archives stay byte-identical across host releases sharing the same ABI.
  - Added `xtask check-abi` and `xtask update-abi-lock` CI drift gates; `.github/workflows/release.yml` now supports independent `abi-v<semver>` SDK releases and skips redundant ABI SDK publication and `hya-bundles` dispatch when a `v<hya>` host release leaves the ABI unchanged.

## Improvements

- **Eliminated spurious ABI drift:**
  - Isolated `PermissionPolicy` (`crates/hya-tool/src/permission/policy.rs`) behind a `PolicyEvaluator` trait object in `PermissionPlane`, split host-only `ToolRegistry` (`crates/hya-tool/src/registry.rs`) and `ModelRegistry` (`crates/hya-provider/src/registry.rs`) out of the ABI boundary, and excluded host-only `crates/hya-runtime-abi/src/scoped.rs`.
  - Added canonical Rust source normalization (`hya_proto::abi_norm`) so edits to comments, formatting, or `#[cfg(test)]` modules never invalidate `abi_digest_v2()`.
  - Locked cross-boundary dependency features (`SDK_FEATURES`) at build time to prevent unrelated workspace crates from silently drifting the Native ABI.
