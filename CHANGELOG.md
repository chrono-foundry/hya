# 0.53.0

## Breaking changes

- **Minimum compatible backend version bumped to `0.53.0`.** The TUI now reads and updates 3-state Project Trust via `GET /v2/projects/trust` and `PUT /v2/projects/trust`, so the `0.53.0` TUI rejects older backends (`< 0.53.0`) during bootstrap, backend switching, and remote entry.
- **Configuration v3 in TOML (ADR-0041):** `config.toml` (`schema_version = 3`), `models.toml` (`schema_version = 1`), standalone `profiles/*.toml`, and `tui.toml` (`version = 2`) replace YAML v2 configs, with XDG + `HYA_HOME` path resolution via `hya-paths`. Credentials live in data-root `auth.json` and machine-written TUI state lives in state-root `tui-state.json`. Run `hya-migration run` to convert existing v2 configs.
- **CLI surface redesign:** daemon commands move under `hya server run|start|stop|restart|status` and `hya server relay ...`; bundle scopes use `--scope user|project`; global `--config`, `--profile`, and `--trust` flags are validated per command capability.
- **Unified `permissions.toml` & 3-state Project Trust (ADR-0042):** permission rule tables move out of `config.toml` into `permissions.toml` (user, project-shared, and project-local layers) using Claude Code rule syntax (`Read`, `Edit`, `Bash`, `WebFetch`, `Mcp`, etc.), while `config.toml` keeps only `permission.model` / `permission.bypass_ignores_deny`. Project directories default to untrusted (`none`) until granted `project` or `all` trust via `hya project trust`, `--trust`, or the TUI startup trust prompt.
- **Native ABI v2 updates:** `hya-provider` and `hya-tool` permission/catalog updates advance `abi_digest_v2()`; rebuild native bundles against `0.53.0`.

## Features

- **Config v3, profiles, and 4-layer model catalog:** layered `config.toml` + `profiles/*.toml`, 4-layer model resolution (config, `models.toml`, cached `models.dev`, local discovery), `{env:...}` / `{file:...}` secret interpolation, generated JSON Schemas (`config`, `models`, `permissions`, `tui`), and `hya config` / `hya profile` CLI inspection.
- **Unified `permissions.toml` engine:** Claude Code pattern syntax with shell AST compound/subshell/redirection decomposition, leading env-assignment stripping, hierarchical `external_dir` matching, per-file `Read(...)` gating in `grep` (both core and `hya/hashline`), `dont_ask` / `yolo` / `plan` permission modes, and `hya permissions` inspection/validation CLI.
- **3-state Project Trust:** `none` / `project` / `all` trust state per canonical project directory stored in `trust.json`, enforced on project-local config, bundles, plugins, MCP servers, and tool execution, with `/v2/projects/trust` HTTP & gRPC RPCs and an interactive TUI trust gate.

## Fixes

- **Security hardening:**
  - Hardened `Bash(...)` permission parsing to recursively inspect subshells, command substitutions, process substitutions, brace groups, leading env assignments, and input redirections.
  - Enforced per-file `Read(...)` deny checks with anti-TOCTOU handle reuse in `hya/hashline` `grep`, hierarchical lexical + canonical path checks for `ExternalDir`, and strict user-layer validation of `permissions_file` and shared project presets (`permission.model = "allow"` and `bypass_ignores_deny = true` rejected in shared `.hya/config.toml`).
  - Re-evaluated pending permission asks when switching a session to `dont_ask` mode, validated and persisted `Always` grants before resolving pending asks, preserved `!cmd` own-call approval on policy-backed planes, and propagated live base catalog updates to untrusted scopes.

## Docs

- Added [ADR-0041](docs/adr/0041-config-v3-toml-and-xdg-paths.md) and [ADR-0042](docs/adr/0042-permissions-toml-and-project-trust.md), updated [CLI reference](docs/reference/cli.md), [Configuration reference](docs/reference/configuration.md), and added permissions and project trust documentation.
