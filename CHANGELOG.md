# 0.53.0

## Upgrading from `0.52.0` or earlier

To upgrade to `0.53.0`, run the updated installer once. This release moves
built-in bundles out of the release archive, switches configuration to Config v3
TOML (`config.toml`, `models.toml`, `profiles/*.toml`, `permissions.toml`), and
raises the minimum compatible backend version to `0.53.0`.

```sh
curl -fsSL https://hya.ed-aisys.com/install.sh | sh
```

## Breaking changes

- **Minimum compatible backend version bumped to `0.53.0`.** The TUI now reads and updates 3-state Project Trust via `GET /v2/projects/trust` and `PUT /v2/projects/trust`, so the `0.53.0` TUI rejects older backends (`< 0.53.0`) during bootstrap, backend switching, and remote entry.
- **Built-in bundles move out of the release archive (ADR-0043):** Hya releases ship the core (`hya`), migration binary (`hya-migration`), Bun, and frontend runtimes. The 21 official bundles ship separately from `chrono-foundry/hya-bundles` with independent versions; the installer adds the official `default` profile automatically (use `--bare` for the core alone).
- **Configuration v3 in TOML (ADR-0041):** `config.toml` (`schema_version = 3`), `models.toml` (`schema_version = 1`), standalone `profiles/*.toml`, and `tui.toml` (`version = 2`) replace YAML v2 configs, with XDG + `HYA_HOME` path resolution via `hya-paths`. Credentials live in data-root `auth.json` and machine-written TUI state lives in state-root `tui-state.json`. Run `hya-migration run` to convert existing v2 configs.
- **CLI surface redesign:** daemon commands move under `hya server run|start|stop|restart|status` and `hya server relay ...`; bundle scopes use `--scope user|project`; global `--config`, `--profile`, and `--trust` flags are validated per command capability.
- **Unified `permissions.toml` & 3-state Project Trust (ADR-0042):** permission rule tables move out of `config.toml` into `permissions.toml` (user, project-shared, and project-local layers) using Claude Code rule syntax (`Read`, `Edit`, `Bash`, `WebFetch`, `Mcp`, etc.), while `config.toml` keeps only `permission.model` / `permission.bypass_ignores_deny`. Project directories default to untrusted (`none`) until granted `project` or `all` trust via `hya trust set`, `--trust`, or the TUI startup trust prompt.
- **Native ABI v2 4-crate boundary:** the native ABI SDK contains four Hya crates (`hya-proto`, `hya-tool`, `hya-provider`, `hya-runtime-abi`) and a pinned Rust toolchain. `hya-provider` and `hya-tool` updates advance `abi_digest_v2()`; rebuild native bundles against `0.53.0`.

## Features

- **Open static bundle registry & Sigstore trust (ADR-0043):**
  - Use `hya bundle registry`, remote `search` and `info`, `install`, and `upgrade` with official or community registries; export a profile with `hya bundle mirror` for offline `file://` installation.
  - Official bundles, ABI SDK archives, and official advisories use GitHub OIDC keyless Sigstore verification; full tool-plane access requires verified official provenance.
  - Former built-in presets can be installed, upgraded, disabled, and removed independently.
  - Use `hya abi info --json` to inspect the running ABI; native packages resolve by target and ABI digest, with `--from-source` and `--auto-toolchain` for pinned source builds; `hya update` can synchronize native packages when the host ABI changes.
- **Config v3, profiles, and 4-layer model catalog:** layered `config.toml` + `profiles/*.toml`, 4-layer model resolution (config, `models.toml`, cached `models.dev`, local discovery), `{env:...}` / `{file:...}` secret interpolation, generated JSON Schemas (`config`, `models`, `permissions`, `tui`), and `hya config` / `hya profile` CLI inspection.
- **Unified `permissions.toml` engine & 3-state Project Trust:** Claude Code pattern syntax with shell AST compound/subshell/redirection decomposition, leading env-assignment stripping, hierarchical `external_dir` matching, per-file `Read(...)` gating in `grep`, `dont_ask` / `yolo` / `plan` permission modes, `hya permissions` / `hya trust` CLIs, `/v2/projects/trust` HTTP & gRPC RPCs, and an interactive TUI trust gate.

## Fixes

- **Security hardening:**
  - Hardened `Bash(...)` permission parsing to recursively inspect subshells, command substitutions, process substitutions, brace groups, leading env assignments, and input redirections.
  - Enforced per-file `Read(...)` deny checks with anti-TOCTOU handle reuse in `grep`, hierarchical lexical + canonical path checks for `ExternalDir`, and strict user-layer validation of `permissions_file` and shared project presets (`permission.model = "allow"` and `bypass_ignores_deny = true` rejected in shared `.hya/config.toml`).
  - Re-evaluated pending permission asks when switching a session to `dont_ask` mode, validated and persisted `Always` grants before resolving pending asks, preserved `!cmd` own-call approval on policy-backed planes, and propagated live base catalog updates to untrusted scopes.
  - Hardened registry client and source builds: rejected HTTPS-to-non-HTTPS URL downgrades, enforced unconditional Sigstore verification for official HTTPS ABI SDK archives, bounded SDK archive decompression, evaluated official provenance per bundle in mixed-registry closures, and swapped only Hya-owned binaries inside `<prefix>/bin/`.

## Docs

- Added [ADR-0041](docs/adr/0041-config-v3-toml-and-xdg-paths.md), [ADR-0042](docs/adr/0042-permissions-toml-and-project-trust.md), and [ADR-0043](docs/adr/0043-bundle-distribution-registry-and-sigstore-trust.md), added the [Open Static Registry Protocol v1](docs/extend/registry-protocol.md) specification, and updated the [CLI reference](docs/reference/cli.md), [Configuration reference](docs/reference/configuration.md), and permissions/trust documentation.
