# 0.58.0

## Changes

- **Tightened kernel prompts, tool notices, and grep limits.**
  - Tightened core system prompt composition and tool/turn notices, and clamped `grep` result limits to keep tool output bounded.
- **Auto-compaction window cap and bare-mode summarization.**
  - Capped the auto-compaction window and added bare-mode summarization with hardened summary extraction, full-cut regeneration fallback, and reversible `</summary>` escaping.
- **Bash reservation lifecycle and budget wait improvements.**
  - Completed `bash` calls now release workspace reservations immediately and detach backgrounded descendants (`&` / `nohup`) after caller acknowledgment, while yielded, cancelled, or abandoned calls remain supervised until group termination finishes.
  - Relaxed the budgeted per-call `bash` wait cap (`budget/5` by default, `budget*2/5` when an explicit timeout is given).
- **TUI transcript cards, markdown highlighting, and dev workbench.**
  - Upgraded transcript rendering with structured transcript cards, markdown syntax highlighting via `highlight.js`, and watched tool renderers.
  - Added live TUI preview against a mock backend with bundle hot reload, scripted scenarios with timeline helpers and a control panel, a scenario gallery, real-server recording, and fixture sync.
- **Workspace consolidation, codebase slimming, and build improvements.**
  - Consolidated the Rust workspace from 21 crates into 6, dropped legacy migration and ABI v2 harnesses, replaced `pbjson` with generated `protojson`, and slimmed the TUI, SDK, web runner, adapters, and scripts.
  - Unified workspace feature graphs, compressed dev debuginfo, consolidated backend integration test binaries, and added `cargo prune-target` in `xtask`.
