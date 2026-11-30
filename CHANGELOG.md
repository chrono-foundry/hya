# 0.52.2

## Bundle distribution

- Hya releases ship the core, migration binary, Bun, and frontend runtimes. The 21 official bundles ship separately with independent versions.
- The installer adds the official `default` profile. Use `--bare` for the core alone, `--profile` to select a profile, or `--registry` to use a static mirror.
- Use `hya bundle registry`, remote `search` and `info`, `install`, and `upgrade` with official or community registries. Export a profile with `hya bundle mirror` for offline installation.
- Official bundles and advisories use GitHub OIDC Sigstore verification. Full tool-plane access depends on verified official provenance. Former built-in presets can be installed, upgraded, disabled, and removed.

## Native ABI

- The native ABI SDK contains four Hya crates and a pinned Rust toolchain. Use `hya abi info --json` to identify the running ABI. The digest can remain stable across host releases.
- Native packages resolve by target and ABI digest. `--from-source` builds from a pinned revision and `--auto-toolchain` permits installing the matching compiler.
- `hya update` can synchronize native packages when the host ABI changes. Hya releases publish SDK archives and ABI manifests for each target and can notify the official bundle release workflow.
