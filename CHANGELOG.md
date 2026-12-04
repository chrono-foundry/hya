# 0.57.1

## Changes

- **Sign out of ChatGPT at OpenAI.** `hya auth logout <provider> [<id>]` now revokes the account's refresh token at OpenAI, then clears its tokens.
  - The account's registration (issued client id and identity, no tokens) stays in `auth-registrations.json`. `hya auth login … --account <id>` signs in to it again without registering a new client. `--forget` deletes the registration.
  - If OpenAI does not confirm the revocation, hya still signs out locally and says so. You can disconnect hya in ChatGPT Settings.
  - `auth.json` keeps the 0.57.0 format.
  - `hya auth list` shows signed-out accounts. `--json` adds `signed_in`.
- **Sign in again to a saved ChatGPT account** with `--account <id>`. Hya passes the account's email as `login_hint`, and while the account is still signed in, its ID token as `id_token_hint`. The ID token goes only into the URL opened in the browser, never into printed or logged output.
- **Native ABI v3: `OAuth` interface revision 3** adds `Revoke`, the sign-in hints, and `OAuthPrompt.secret_query`. Revision 1 and 2 bundles keep working. `abi_version` stays 3.0.0.
- **`hya/openai-oauth` 0.2.0** implements revision 3. It joins the `default`, `minimal` and `providers` profiles of the v2 registry, so `hya bundle install --profile default` includes Sign in with ChatGPT.
- **`openai-codex` migration.**
  - `hya-migration` turns old `openai-codex` providers and model overrides into `openai-chatgpt` providers served by `hya/openai-oauth`. It replaces the retired `chatgpt.com/backend-api/codex` route with `https://api.openai.com/v1`.
  - Configs and credentials that still use `openai-codex` fail with the command to run.
  - **Breaking:** old `openai-codex` sign-ins cannot be reused. Sign in again with `hya auth login <provider> --oauth chatgpt-plan`.
