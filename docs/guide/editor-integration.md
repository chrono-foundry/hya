# Editor Integration (ACP)

Prefer working inside **Zed** or another editor that speaks the [Agent Client Protocol (ACP v1)](https://agentclientprotocol.com/protocol/v1/overview)? Your editor can launch `hya acp` automatically—no plugins to compile and no separate API keys to maintain.

Behind the scenes, `hya acp` connects straight to your local Hya background server (starting it on demand). That means your editor, terminal TUI, and browser WebUI all share the exact same sessions, model credentials, and `permissions.toml` rules.

## Connect Zed

Open `~/.config/zed/settings.json` and add `hya` under `agent_servers`:

```json
{
  "agent_servers": {
    "hya": {
      "type": "custom",
      "command": "hya",
      "args": ["acp"]
    }
  }
}
```

Open any project folder in Zed, open the Agent panel, select **hya**, and start chatting.

Want a separate entry pinned to a specific starting model? Pass `--model` before `acp`:

```json
{
  "agent_servers": {
    "hya-opus": {
      "type": "custom",
      "command": "hya",
      "args": ["--model", "anthropic/claude-opus-4-6", "acp"]
    }
  }
}
```

### Connecting ACP orchestrators (Paseo, T3 Code)

Desktop orchestrators connect via `hya acp` the same way, and often open short-lived background sessions to generate thread titles, branch names, or commit messages. Give metadata generation its own `--temp` entry so throwaway threads clean themselves up automatically without cluttering `/sessions`:

- **T3 Code:** Under **Settings → Providers → Add provider → Local ACP command**, add `hya` with argument `acp` for coding threads, plus a second entry (`hya` with arguments `acp` and `--temp`) selected as your **Text generation model**.
- **Paseo:** Add `"hya": { "extends": "acp", "command": ["hya", "acp"] }` for regular sessions, and `"hya-temp": { "extends": "acp", "label": "hya (temp)", "command": ["hya", "acp", "--temp"] }` under `agents.metadataGeneration.providers`.

## What works inside the editor

- **Shared session history:** Your editor's history menu lists Hya sessions from the current folder. Reopen any chat to replay its full transcript, reasoning, tool calls, and todo plan—or start a task in Zed and pick it up in your terminal with `hya -c`.
- **Live streaming & inline diffs:** Replies, reasoning thoughts, tool calls, file edit diffs, todo checklist updates, and context-window usage stream live as Hya works.
- **Mode, model & effort menus:** Switch permission modes (`default`, `accept_edits`, `plan`, `dont_ask`, `bypass`), active models, and reasoning effort levels right from the editor's dropdowns.
- **Files, screenshots, `/commands` & MCP:** Mention files, paste or drop images, run Hya `/commands` and [Skills](skills-commands-and-mcp.md) from the editor's slash menu, and bring along any stdio or HTTP/SSE MCP servers configured in your editor.

### Answering the agent's questions

When your ACP client advertises `elicitation.form` during initialization, Hya sends
one `elicitation/create` form per request, even when the agent asks several questions
at once. The form supports free text, single-choice and multi-select questions,
and a separate custom text field when the agent allows another answer. Hya trims
custom text before using it. Blank custom fields leave selected choices in place.

Form fields use zero-based keys such as `q0` and `q0_custom`. For batches of
11 or more questions, Hya pads the indices to keep each question beside its
custom field. An 11-question batch starts with `q00` and `q00_custom`.

Clients without form support receive one `session/request_permission` chooser per
single-choice question. The chooser offers the declared options and a Cancel
button. Cancel dismisses the whole request. If any question in a request needs
free text or multi-select, the tool reports that the client needs `elicitation.form`.
Use a form-capable client to answer those questions, such as Paseo with
`@getpaseo/plugin` 0.18.2 or later.

### Approving tool calls in the editor

Hya executes reads, edits, and shell commands inside its daemon and applies your [Project boundaries](projects-and-permissions.md). The daemon records `/undo` snapshots for structured edits such as `write`, `edit`, and `apply_patch`. Files changed only by shell commands stay as they are after `/undo`. Permission prompts appear in your editor panel, and Hya groups calls that share a pattern into a single prompt.

| Editor choice | What it approves |
| --- | --- |
| **Allow for this step** | The current batch of matching tool calls |
| **Allow for this turn** | Matching calls for the rest of the current turn |
| **Allow for this session** | Matching calls for this session (revoke anytime in `/rules`) |
| **Always allow** | Saves a permanent rule in `permissions.toml` (when offered) |
| **Deny** | Rejects the tool call or group |

### Context usage and estimated cost

Hya includes the cumulative session cost in ACP `usage_update.cost` as
`{ "amount": ..., "currency": "USD" }` when it has priced usage. The total
includes subagents at any depth. If only some calls have a known price, the
amount covers only those calls; ACP has no separate partial marker. If no calls
have a known price, Hya omits `cost`. These are estimates based on the prices
resolved when the usage was recorded, not a provider invoice. See
[model pricing configuration](../reference/configuration.md).

### How editor sessions behave

- **Unused chats leave zero clutter:** Opening the Agent panel without sending a message creates a temporary placeholder that disappears automatically when closed.
- **Closing a tab is safe:** Closing an editor tab cancels any active turn and stops session-scoped stdio MCP servers, while leaving your background server and saved conversation intact.
- **Concurrent prompts wait cleanly:** If you send a message from Zed while the same session is finishing a turn in your terminal, `hya acp` waits a moment and runs your prompt next in line.
- **Survives `hya update` and `hya server restart`:** Both replace the background daemon with one on a new port. A running `hya acp` follows it on the next request (or starts a daemon, as at launch, if none is running), open sessions keep receiving updates, and the next prompt reattaches the session's editor MCP servers—no editor or orchestrator restart needed. A prompt that was running when the daemon stopped ends with an error; send the next one to continue. The `hya acp` process itself keeps the version it started with until the editor relaunches it.

## Quick troubleshooting

| Symptom | Fix |
| --- | --- |
| **Edits in an open tab aren't seen by Hya** | Save the buffer first (`Cmd+S` / `Ctrl+S`)—Hya reads files on disk through its daemon rather than unsaved editor memory. |
| **`hya: command not found` on launch** | Desktop GUI apps sometimes miss `~/.local/bin` in `PATH`. Run `which hya` in a terminal and put the full path (e.g. `"/home/alex/.local/bin/hya"`) in `"command"`. |
| **A new chat fails with ``MCP server `<name>` failed during <phase>``** | One of the MCP servers your editor passes could not start, so Hya refuses to open the session (JSON-RPC error `-32012`). The message names the server and the step that failed: `connect`, `initialize`, or `tools/list`. Start the server by hand, or remove it from the editor's MCP settings. Malformed MCP settings, such as a relative stdio command, still fail with `-32602 Invalid params`. |
| **Empty model dropdown or `auth_required`** | Configure a provider once via `hya provider add`, `hya auth login`, or `/key` in `hya` ([Models, Providers & Auth](models-and-auth.md))—or test offline with `"args": ["--model", "hya/offline", "acp"]`. |
| **Strange errors right after `hya update`** | Run `hya server restart` once so any already-running background daemon upgrades to match your new `hya` binary. |
| **Need access to a sibling repository** | Add the second folder as a root on your Project via `/project` in `hya` (or `additional_directories` in `permissions.toml`). |

For background server logs, custom ports, and environment variables, see [Background Server & Remote Relay](../advanced/daemon-and-relay.md) and [Troubleshooting, Paths & Environment](../reference/troubleshooting.md).
