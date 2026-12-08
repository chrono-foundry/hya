# 0.60.0

## Highlights

- **Multi-language JS process provider bundles (#165, #185, #187).**
  - Added host runtime support for out-of-process JavaScript/TypeScript provider bundles speaking JSON-RPC over stdio (with `--protocol-smoke` verification, isolated per-provider credentials, bounded stream framing, and strict event scoping), enabling `hya/provider-anthropic` to run on the official TypeScript `@anthropic-ai/claude-agent-sdk`.
- **Multi-account provider storage, declarative accounts, and ABI v3 account-selection primitives (#167, #186).**
  - Extended `auth.json` to store multiple labeled API-key and OAuth accounts per provider with optional bound `base_url` and `headers`, plus declarative `[providers.<id>.accounts.<label>]` declarations in `models.toml`.
  - Added Native ABI v3 `bundle.Hook` rev 2 (`provider.select_account` with `pool_exhausted`, `provider.attempt` with `attempt_id`) and `host.ProviderAccounts` (interface 14, rev 1) so community bundles such as `anyin233/switch` can manage account pooling, failover, and probing across both `HttpProvider` and `ProcessProvider` routes with pinned retry endpoints and sanitized hook diagnostics.
- **`hya migrate` for Claude Code, Codex, and Pi configs (#166, #183, #187).**
  - Added `hya migrate` (with preview, conflict checking, secret hygiene, atomic non-destructive writes, and a first-run onboarding hint) to import providers, credentials, MCP servers, skills, and commands from existing Claude Code, Codex, and Pi installations.
- **Clean-exit session resume hint (#164, #182, #187).**
  - Interactive TUI sessions now print a shell-quoted `hya --resume <id>` command (targeting the active daemon/server when applicable) upon clean exit, skipping ephemeral or archived sessions and redacting credentials in attach logs.

## Fixes

- **Native ABI v3 RPC envelope overflow handling (#178, #184, #187).**
  - Added a 16 KiB per-packet inline text spill budget, increased the `Protocol.Encode` / `CompactRequest` provider envelope ceiling to 4 MiB, introduced `ProviderError::Encode`, and ensured overflow diagnostics never leak prompt or tool payloads (including untrusted peer status-8 frames).
- **Security and correctness hardening across migration, native ABI v3, stdio transport, and TUI exit paths (#187).**
  - Hardened migration credential-to-endpoint binding, literal header/URL secret filtering, symlink-safe parent/leaf directory installation, and exclusive no-force writes; fixed oversized stdio notification handling, standalone gRPC resume hints, and exit-file permission preservation.
