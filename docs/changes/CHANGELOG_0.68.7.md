# 0.68.7

## Changes

- **Send headers to remote MCP servers (#738).** Set `headers = { Authorization = "Bearer {env:DOCS_TOKEN}" }` under `[mcp.<name>]` to use a server that needs a token. `hya migrate` imports these headers from Claude and Codex, except literal values that can be secrets.
- **Make several edits to one file in a single call (#740).** The built-in `edit` tool accepts `edits = [{ old, new }, ...]`. If one of them is ambiguous or overlaps another, the file stays unchanged. Single replacements work as before.

## Fixes

- **New upstream models show up on their own.** A provider with a `models` list in `models.toml` kept the model list from its first discovery until someone refreshed it by hand. The server now renews every list older than `catalog.refresh_ttl_hours` (24 by default), at startup and in an hourly check. Chats, the model picker and provider edits don't wait for it, and a failed request keeps the current list. `hya model list --refresh` still fetches at once. See [when Hya renews model lists](https://hyagent.ai/docs/reference/configuration/#provider-and-model-declarations-modelstoml).
- **ACP sessions no longer block each other (#695, #739).** A slow session load, MCP start or history replay held up cancellation, steering and permission replies of every session in the editor. Requests now queue per session.
- **Stop works at any time in ACP editors (#687, #696, #739).** Stopping while a steering turn starts no longer starts the turn, and `/hya-stop-turn` finds the running turn after a resume or a cancelled wait.
- **Steering in ACP editors shows its whole turn (#689, #691).** Early output, permission requests and usage could be missing. Errors now reach the editor, and expired sign-ins are refreshed.
- **ACP dialogs close when they are answered elsewhere (#692).** Permission requests and questions, including those of subagents, stayed open after another client or a timeout resolved them.
- **ACP sessions keep their MCP tools and settings (#688, #697, #739).** Tools could disappear after the server was replaced or a reload failed. A failed reload now restores the previous roots, model and instructions.
- **ACP history stays correct after a reconnect (#693, #694).** User messages could appear twice, and text after a gap could be damaged.
- **Failed file edits give their reason in ACP editors (#690).** The editor showed only the diff.
- **`hya exec` retries after a brief lookup error (#686).** One failed session lookup made it ignore later permission requests of that subagent.
