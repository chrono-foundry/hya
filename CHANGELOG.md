# 0.63.0

Adds native ABI v3 interfaces for runtime context, pending interactions, turn identity, and tool-aware permission reviews; bundle prerequisites and dedicated profiles; and Bash service jobs that outlive headless runs. Tool scheduling is now per session, so one pending prompt no longer blocks other sessions on the daemon.

## Features

- **Bundle prerequisites (#375, #395).** Archive, Git, Claude, and registry targets install in one batch with their prerequisites resolved against installed bundles, overrides, and configured registries. `hya bundle install` accepts several targets and `--no-deps`. The CLI, `hya.v2`, TUI, and doctor report inactive bundles and why their commands are unavailable.
- **Dedicated bundle profiles and server-only services (#374, #400).** Bundle manifests can declare dedicated profile defaults; per-profile enable and disable overrides are stored in the registry. `hya bundle install --profile-setup` creates a missing profile. `services.run_in: server` limits a service to the server lifecycle.
- **Bash service jobs (#391, #404).** `bash {background: true, service: true}` runs in its own process session and survives headless exit and subagent completion; job stop, session archive, and graceful server shutdown still stop it. Headless exec waits for the lead's finite background jobs and delivers their notices as continuation turns. `job list` and the TUI show the service flag.
- **Headless tool-free fallback (#392, #402).** When a headless run stops after a plain-text reply with no tool run and no continuation notice, the model gets one notice to start work. This can add one model call.
- **Native runtime context (#373, #394).** `CatalogReader.GetRuntimeContext` (revision 2) reports the host's resolved profile, paths, and process kind; the Rust SDK exposes it as `ctx.host().runtime_context()`.
- **Native pending interactions (#370, #397).** Bundles can observe `interaction.requested` / `interaction.resolved`, list and answer pending permission and question prompts, filter `permission.ask` by `agents`, and let deferred approvals expire.
- **Tool input on `permission.ask` (#372, #403).** Intercepts receive the tool call and a truncation flag (`Hook` revision 3). `TURN`/`SESSION` approvals are keyed on the full call, so allowing one `write` no longer allows a different `write` to the same path.
- **Turn identity and targeted cancellation (#376, #405).** `TurnRunner` revision 2 assigns each turn a UUIDv7 ID, reports it in status and outcomes, and can cancel a specific turn. Omitting the ID keeps session-wide cancellation.

## Fixes

- **Per-session tool scheduling (#390, #398).** The daemon-wide workspace reservation is gone: an unanswered `ask_user` or `plan_exit` blocks only its own session. Calls in one batch are ordered by their resolved effects, and disjoint file writes can overlap. Bash no longer takes Git snapshots; MCP `readOnlyHint` is honored.
- **Orphaned tool processes (#385, #387).** On Linux, `bash` processes carry an owner marker; a watchdog and a startup sweep kill them when their hya process dies without cleanup.
- **Unanalyzable Bash in bypass mode (#393, #399).** Commands static analysis cannot classify follow the active permission mode instead of always asking, so headless exec no longer rejects them. A Bash deny rule still fails closed and the error names it.
- **ACP question batches (#386, #396).** The ACP bridge sends a whole question batch as one form, offers per-question choosers to clients without forms, and returns a capability error when a batch cannot be shown.
- **Empty `notify` on foreground Bash (#381, #382).** `"notify": ""` is treated as unset instead of being refused.

## Docs

- **Hashline is opt-in (#388).** `hya/hashline` is no longer in the `default` and `minimal` profiles; install it on its own.

## Internal

- **Release signatures use Rekor v2.** `release.yml` signs `SHA256SUMS` and the ABI SDK and kit archives with cosign v3 against Sigstore's Rekor v2 log and timestamp authority, retrying each file. hya 0.61 and later already verify these bundles. GitHub build attestations no longer block a release when Rekor v1 is down.
- **CI (#384, #401, #406).** macOS jobs run on `macos-26`; watchdog, shell-timing, foreground Bash leftover, and SQLite read-timeout tests are stabilized.
