# 0.62.1

Fixes the one-line installer on hosts without a global `bun` (#357), verified by `install-smoke` on Linux x86_64, Linux aarch64, and macOS aarch64 with `0.62.1-rc.1`. No code changes since `0.62.1-rc.1`.

## Fixes

- **Bundle self-checks use the Bun hya manages (#357, #362).** `hya bundle install` and `hya bundle verify` launch a `bun` self-check with a non-empty `$BUN`, then `<prefix>/lib/hya/bin/bun`, then `bun` on `PATH`. The one-line installer's default profile install no longer fails on hosts without a global `bun`.
- **Pre-tool durability barriers wait out transient storage stalls (#365, #371).** While the store is only degraded (for example an external SQLite write lock held past the 2 s write timeout), committing a round's tool calls before the tools run waits up to 10 s for recovery instead of failing the turn. It still stops when the turn is cancelled and fails at once on a permanent writer halt. See "Storage stalls and durability" in `docs/advanced/tuning.md`.
- **Provider discovery uses the account endpoint (#330).** Catalog discovery sends a saved account's credential to that account's endpoint, and one bad credential no longer fails resolution for the other providers.
- **Test flakes (#354, #355, #356; #359, #360, #361).** The remote TUI spec waits for the project switch before checking `/status`; MCP and ACP connection-refused tests use port 1 instead of a released ephemeral port; the PTY test terminal waits for focus reporting before sending focus events.

## Internal

- **Faster PR CI (#369).** The PR pipeline runs fewer, consolidated test suites.
- **`hya-backend` split into layered crates (#377).** `hya-version`, `hya-relay-net`, `hya-store`, `hya-tools`, and `hya-engine` are extracted and re-exported from `hya-backend`, which cuts dev build time and memory. No user-visible behaviour change.
