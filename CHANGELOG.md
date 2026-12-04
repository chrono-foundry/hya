## Unreleased

- OAuth revision 3 supports renewable-session revocation and browser-only ID-token hints for saved accounts.
- **Breaking:** `hya auth logout` retains OAuth registrations with issued client IDs. Use `--forget` to delete them. Hya 0.57.0 cannot read an `auth.json` containing a signed-out account. `hya auth list --json` adds `signed_in`.
- **Breaking:** Legacy `openai-codex` providers migrate to `hya/openai-oauth` and require a new `chatgpt-plan` sign-in.

# 0.57.0

## Changes

- **Sign in with ChatGPT.** Native ABI v3 adds revision 2 of the `OAuth` and `OAuthHost` interfaces. A flow can now:
  - keep the client id an issuer hands out at sign-in;
  - receive a stable per-installation host id (`<data>/oauth-host-id`);
  - require the localhost callback;
  - read the callback's query parameters;
  - check ID-token claims without ever holding the token.

  With the `hya/openai-oauth` bundle, `hya auth login chatgpt --oauth chatgpt-plan` uses OpenAI's official Sign in with ChatGPT flow for open-source apps. Revision 1 bundles keep working. `abi_version` stays 3.0.0.
- **Several accounts per provider.** Each login adds a numbered account (`1`, `2`, …) and makes it the one requests use.
  - `hya auth use <provider> <id>` switches the active account.
  - `hya auth logout <provider> [<id>]` removes one account.
  - `hya auth login … --account <id>` signs in again to a saved account. It reuses that account's registration and refuses a sign-in as anyone else.
  - A new API key replaces the provider's earlier API key.
  - `auth.json` keeps its old format for a provider with a single account.
- **`hya auth list [<provider>] [--json]`** replaces `hya auth status`, which stays as an alias. It shows each configured provider with its accounts: type, account email or id, expiry, and which one is active.
  - **Breaking:** the `--json` output is now one object per provider with an `accounts` array.
- **`hya/provider-openai` 0.3.0 drops the `openai-codex` provider kind and its login.** That login borrowed the Codex CLI's OAuth client, which OpenAI does not offer to third-party apps.
  - To migrate, run `hya bundle upgrade --all -y`, install `hya/openai-oauth`, and sign in with `hya auth login chatgpt --oauth chatgpt-plan`.
- **Code Mode scripts are TypeScript.** Type-only syntax is erased in place, so line and column positions stay exact. `enum`, `namespace`, decorators and class modifiers are refused with a located error.
  - Tools are declared to scripts as TypeScript methods of `tools`. In `only` mode, the `code-mode__run` description declares the hidden tools, up to about 3000 tokens.
  - `describeTool(name)` now returns `{name, description, declaration}` instead of `input_schema`.
  - New script global `searchTools(query, {limit, namespace})` searches the tools a script may call.
- **MCP exposure tiers.** `[mcp.<server>]` takes `exposure` (`code`, `direct` or `hidden`), a per-tool `tool_exposure` table with `*` patterns, and a `description`.
  - **Breaking:** the default is `code`. When Code Mode is offered to the agent, a server's tools are no longer offered directly: scripts call them, and the Code Mode description lists the server as a namespace. Set `exposure = "direct"` to keep the old behavior. Without Code Mode, tools are offered as before.
  - New script global `describeNamespace(name)` returns a server's description, its `initialize` instructions and its tools.
- Hya is released under the MIT license.
