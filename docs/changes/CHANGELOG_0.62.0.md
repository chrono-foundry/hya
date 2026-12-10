# 0.62.0

## Highlights

- **Background bash jobs, terminal input, notify wakes, and the `job` tool (#200).**
  - Added background execution for long-running shell commands with persistent job logs, terminal input forwarding, completion wake notifications, and the core `job` tool for inspecting, feeding, and stopping background jobs.
- **Signed `hya update` releases and update lifecycle hardening (#337, #348).**
  - `hya update` now verifies official release `SHA256SUMS` against the keyless Sigstore `cosign` bundle (`SHA256SUMS.sigstore.json`) published by `.github/workflows/release.yml`, rejecting unsigned releases and downgrade replays to pre-signing tags.
  - Added interruption recovery, stale staging cleanup, post-commit failure handling, and managed runtime pin preservation across updates.
- **Dual-track AST Bash permission analysis with `brush-parser` (#329).**
  - Replaced the handwritten shell byte scanner with a `brush-parser`-backed dual-track AST analyzer that restricts automatic `Bash(<prefix> *)` allow rules to strictly literal commands (while gating interactive `job` TTY input separately) and enforces deterministic token, nesting, and byte budgets.
- **Multi-question ask interaction support (#353).**
  - Multi-question prompts now collect and submit answers for every question in the prompt.

## Fixes

- **Security hardening across host git, built-in tools, loopback/web PTY, and TUI extensions (#324, #325, #328, #332, #333, #336, #341).**
  - Neutralised repository git configuration, gated host-side git operations on project trust, and moved git helpers off async worker threads (#332).
  - Hardened `local://` path confinement, bounded `read`/`bash` outputs, made `bash` spill and background job log paths symlink-safe with `0700`/`0600` private fallbacks, avoided blocking on stalled FUSE/NFS mounts during process-group teardown, and refined watch skip lists and seccomp checks (#336).
  - Refused cross-origin browser requests on the loopback API (#333), authenticated `hya-tui-web` PTY WebSockets by `Host` and `Origin` (#324), and hardened upload, child-process, and socket lifecycles (#325).
  - Keyed TUI extension caches and trust per backend and blocked Bun macro host execution during extension bundling (#328); improved `permissions.toml` resilience, bypass-preset guards, and scoped grants (#341).
- **Engine, store, compaction, and server v2 reliability (#203, #343, #344, #346, #350, #352).**
  - Fixed pre-start turn cancellation, sidecar shutdown, scope pinning, and batch event commits (#343); corrected compaction token accounting, fork usage estimation, revert/redo durability, and symlink-aware `AGENTS.md` context walks (#346).
  - Isolated failing bundle `ProjectionReducer`s during projection replay (#352); hardened SQLite store per-connection read interrupts, write paths, recovery, and cancel safety (#350).
  - Hardened server v2 PTY sessions, optional request bodies, relay early data, file modes, and stale question pruning (#344), and stopped leaking `HYA_READY_FD` into spawned server commands (#203).
- **Providers, MCP transports, plugins, bundles, and Native ABI v3 (#197, #199, #334, #335, #338, #342, #345, #347, #349, #351).**
  - Hardened the OpenAI chat decoder and bounded provider HTTP response bodies (#334); preserved account settings across OAuth/registry operations, validated catalog pricing, and forwarded model call options (#342); removed unsupported `top_p` from `chat.params` hooks (#335).
  - Tolerated interleaved MCP frames, bounded payload sizes, and honoured transport timeouts (#345); failed closed on guard hooks and isolated plugin child process groups (#351).
  - Hardened Native ABI v3 completion conduits, teardown, logging, locks, and event write scopes (#349), plus bundle runtime reconciliation, generation publication, lazy loading, stream governing (#347), registry JS successors/locks/cleanup (#338), array tool schema validation (#197), and conflict hints (#199).
- **CLI, ACP, and TUI polish (#195, #196, #326, #339, #340).**
  - Derived TUI busy state from the projection, guarded selection/history paging, re-armed prompt shortcuts when cards reappear after overlays/focus/resize (#326), and published finished replies atomically with turn end (#339).
  - Fixed routed `exec`, launcher diagnostics, loopback proxy handling, SIGQUIT terminal echo restoration, SDK enum alignment, and relay doctor checks (#340); made ACP follow restarted daemons across `hya update`/`hya server restart` (#196) and report MCP startup errors with `-32012` server and phase details (#195).
