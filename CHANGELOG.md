# 0.59.3

## Highlights

- **OpenCode-style `bash` timeout kills process groups immediately (#180).**
  - Built-in `bash` now defaults to a **120-second** timeout (down from 300 s) and terminates the command's entire process group when a timeout expires instead of leaving it running in the background. Tool output preserves captured stdout/stderr and instructs the agent to pass an explicit larger `timeout` (in seconds) if the command needs longer.
- **Tool-result images forward to custom/unknown-capability models (#179).**
  - `HttpProvider::sends_tool_images` now forwards tool-result images (such as PNGs from `read`) whenever `modalities.input` does not explicitly exclude images (`image_input != Some(false)`), matching prompt-attachment handling and fixing custom/proxy models configured with `models_dev = false`.
- **Single-engine permission model with five builtin modes (#172).**
  - Removed the legacy permission rules engine and unified `PermissionModel` around the five builtins (`default`, `accept_edits`, `plan`, `dont_ask`, `bypass`), compiling session snapshots under the plane's active mode so subagents and parallel batches in `bypass`/`--yolo` no longer hang on mismatched prompts (#172, #179).
- **Deliverable gate under `--time-budget` (#171).**
  - Headless budgeted runs track absolute paths mentioned in the prompt that do not exist at startup and prompt the model to create any missing deliverables before ending the run (up to two follow-up turns; disabled unless `--time-budget` is passed).
- **Per-profile servers and persistent TUI prompt history (#169, #170).**
  - Configuration profiles now isolate their own state directories, servers, and bundle enable/disable overrides, with `session list --all-profiles` (#169).
  - The TUI composer persists prompt history per working directory with Claude Code / Codex-style recall (#170).

## Fixes

- **TUI slash commands, startup trust, layout hints, and `/exit` cleanup (#168, #174, #175, #176, #177).**
  - Re-read the session command catalog when switching sessions/agents and exclude stripped native libraries from TUI extension files (#168).
  - Run only typed, completed, or picked commands on command-pane Enter, keep selections across catalog refreshes, archive command-only sessions on `/exit`, rehydrate after trusting a project at startup, and fix the `/layout split` hint in `/extensions` (#174, #175, #176, #177).
