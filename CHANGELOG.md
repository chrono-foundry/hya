# 0.68.5

## Fixes

- **Keep slow context summaries connected.** Hya used to close the model connection after two minutes, even when the provider was still working. This could discard the summary and its token usage or cause a gateway to end the run. Hya now waits for the provider to finish, subject to its connection and stream timeouts. With `--time-budget`, each summary still gets up to a quarter of the remaining time.
- **Recover pending execution notices (#735).** After an interruption, the next turn receives completion and loss notices that never reached the transcript.
- **Make MCP tools available on the first request (#729).** `hya exec` waits for configured MCP servers to connect before sending the first prompt.
- **Explain bundle load failures (#730).** `hya bundle list` shows which bundles the running daemon failed to load and why.

## Changes

- **Subagents can start and submit reports without approval by default (#728).** Tool calls still follow your permission rules. To review each launch, add `ask = ["Task"]` to `permissions.toml`.
- **File denies cover literal shell paths (#733).** For example, denying `Read(.env)` also blocks `cat .env`. Variables, globs and paths opened inside scripts remain outside this check.
- **Choose Auto for new sessions (#726, #732).** Fresh installs with the default bundle profile include `hya/auto-review`. Use `default_mode = "Auto"` or a bundle mode ID in `permissions.toml`. On an existing install, add the bundle with `hya bundle install hya/auto-review -y`.
- **Share tools with a trusted bundle (#731).** Add its ID to `bundles.full_tool_plane` in your user configuration to give its agents access to your other tools and skills.
- **Defer workspace monitoring (#727).** Hya starts monitoring a workspace when a tool first requests `workspace.state`, avoiding the initial scan for sessions that never use it.
