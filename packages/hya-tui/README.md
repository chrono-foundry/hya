# Session lifecycle display

The sessions picker protects team members from deletion, and the transcript
marks revived episodes separately from context compaction.

Open `/sessions`, highlight a root session, and press Ctrl+D to confirm deletion.
For a row whose `SessionInfo.parent` is set, Ctrl+D stays in the list and shows
“Archive the subagent or delete the root”; it sends no delete request. For example,
a child beneath a root can be opened or renamed, while deletion targets its root.

A system message beginning with `HYA_COMPACTED_CONTEXT\nPRIOR HANDOFF (generation N)\n`
starts a revived episode. The transcript shows the plain boundary
“resumed from handoff (generation N)” and retains the handoff text. `N` is a
nonnegative integer. Other compacted-context summaries retain the context
compacted divider; no API or event contract changes.

Picker actions may supply `disabled?: (row: PickerRow) => string | undefined`.
A returned reason keeps the picker in list mode and becomes its hint, before
rename or confirmation can begin; `undefined` permits the action.

## TUI preferences and state

Keep declarative preferences in `tui.toml` version 2. Use `/config init` to
create a commented template and `/config` to inspect warnings. For example:

```toml
#:schema https://hya.ed-aisys.com/schema/v3/tui.json
version = 2
theme = "ember"
vim = true
notifications = false
permission_mode = "manual"

[keys]
F6 = { command = "/layout focus left", scope = "workspace" }

[panes."hya/multi-agent#subagents"]
enabled = false
```

Use `/config reload` or `/reload` after editing. `/reload theme` and
`/reload keybindings` refresh their respective settings. Interactive changes
made with `/theme`, `/vim`, `/notifications`, `/permissions`, and `/keybind`
are stored in `tui-state.json`. On startup and reload, saved overrides win
over TOML, which wins over built-in defaults. The saved `keybindings` map
overrides the entire TOML `[keys]` table, including when the saved map is
empty. A reloaded permission default takes effect for newly created sessions.

The TOML preference fields are `theme` (a built-in theme name or `"auto"`),
`vim` and `notifications` (booleans), `permission_mode` (a non-empty mode ID),
and `keys` (shortcut labels mapped to tables with a slash-command string
`command` and `scope` of `"workspace"` or `"conversation"`). Pane tables
are keyed by bundle and pane ID, with optional boolean `enabled` and
additional preserved settings. `enabled = false` hides the corresponding
extension pane. Named presets can include pane tables and extend another
preset up to eight levels. Top-level pane fields override inherited ones.
Existing component tables such as `[todos]` and `[subagents]` still configure
the built-in dock.

The optional state fields are `theme`, `vim`, `notifications`,
`permissionMode`, and `keybindings` (the saved bindings map also accepts
`null` to disable a shortcut). It also stores `paneLayout` (a version 4
split tree with `root` and `active` pane ID), `seenNotices` (string array), `extensionEnabled` and
`extensionTrusted` (bundle IDs mapped to booleans), and `extensionSandbox`
(`"best-effort"`, `"required"`, or `"disabled"`).

`HYA_TUI_STATE` selects the JSON file, followed by the legacy
`HYA_TUI_CONFIG` override and then `tui-state.json` under
`$HYA_HOME/state`, `$XDG_STATE_HOME/hya`, or `~/.local/state/hya`.
`HYA_TUI_TOML` selects the TOML file, followed by a sibling `tui.toml`
when `HYA_TUI_CONFIG` is set, and then `tui.toml` under
`$HYA_HOME/config`, `$XDG_CONFIG_HOME/hya`, or `~/.config/hya`.
