# Models, Providers & Auth

Hya is not locked to any single AI company. You can connect Anthropic, OpenAI, Google Gemini, xAI Grok, OpenRouter, or a local server like Ollama, vLLM, or LM Studio—and switch between them mid-chat.

If you haven't set up any provider yet, Hya uses its built-in **`hya/offline`** model, which echoes your messages back locally so you can test the app offline.

---

## Option 1: Set up inside Hya with `/key` (Easiest)

Open `hya`, type **`/key`**, and press **Enter**.

- Press **`a`** to add a new provider (give it an ID like `anthropic`, pick its protocol, enter the base URL, and paste your API key).
- Press **`k`** on an existing provider to set or replace its API key.
- Press **`r`** to pull the latest list of models from that provider.
- Open a provider with **Enter** and press **`t`** on any model to send a tiny `"hi"` test ping—you'll see in under a second whether your key and URL work!

Changes you make in `/key` take effect **immediately**—no restart needed.

### Which protocol should I pick?

| Protocol (`kind`) | Use it for | Typical `base_url` |
| --- | --- | --- |
| `anthropic` | Anthropic Claude API (and Anthropic-compatible gateways) | `https://api.anthropic.com/v1` |
| `openai-response` | OpenAI's modern Responses API (`gpt-5`, reasoning models, native compaction) | `https://api.openai.com/v1` |
| `openai` | Standard OpenAI Chat Completions (OpenRouter, DeepSeek, Ollama, vLLM, LiteLLM) | `https://openrouter.ai/api/v1` or `http://127.0.0.1:11434/v1` |
| `google` | Google Gemini API | `https://generativelanguage.googleapis.com/v1beta` |

---

## Option 2: Sign in with a subscription (OAuth)

Use browser sign-in for a ChatGPT subscription or xAI Grok Build. Enable the `hya/openai-oauth` bundle for ChatGPT sign-in. It uses a loopback callback and opens your browser by default.

Installing, upgrading, enabling, or disabling a user-installed provider bundle
updates the running backend's provider kinds and configured routes. All sessions
use the current routes on their next model request. If a bundle's new provider
registrations fail to load, the bundle command reports the error and the backend
keeps the last working version of that bundle and its routes. A failed first
install has no active bundle or routes.

```sh
# Sign in with ChatGPT
hya bundle install hya/openai-oauth
hya auth login chatgpt --oauth chatgpt-plan

# xAI SuperGrok / Grok Build
hya auth login grok --oauth grok-build

# See each provider and its accounts (* marks the one in use)
hya auth list
```

Add `--browser` if you want Hya to open the login URL in your default browser automatically.

A provider can hold several numbered accounts. To sign in again to a saved account, pass `--account <ID>`. Hya reuses its issued client ID, verifies the account identity, and makes it active after sign-in. For ChatGPT, the browser receives the saved email when available and the ID-token hint while that account is signed in. An API key replaces the provider's earlier API key.

```sh
hya auth use chatgpt 1
hya auth logout chatgpt 1
hya auth login chatgpt --oauth chatgpt-plan --account 1
hya auth logout chatgpt 1 --forget
```

Logout attempts to revoke the renewable session and then clears the local tokens. Hya keeps the issued client ID and saved identity in `auth-registrations.json` alongside `auth.json`. Hya also keeps its host ID for a later sign-in. Use `--forget` to delete the account registration locally. If remote revocation could not be confirmed, you can disconnect the app in ChatGPT Settings. The lowest-numbered signed-in account takes over when the active one signs out.

### Upgrade from the retired Codex login

Install and enable `hya/openai-oauth`, then run `hya auth login <provider> --oauth chatgpt-plan` using your old provider ID. This sets its kind to `openai-chatgpt` and its base URL to `https://api.openai.com/v1`. Change any explicit `openai-codex` model kind overrides to `openai-chatgpt`. The offline migration rewrites legacy YAML provider declarations and omits the retired OAuth credentials. If the old credentials are already in `auth.json`, you can remove them with `hya auth logout <provider> <account> --forget`.

---

## Configure providers in `models.toml`

Put provider declarations beside the active `config.toml`, or set a path
through `models_file` or `HYA_MODELS_CONFIG`. For example, with Ollama running
locally, save this as `models.toml` and run `hya models ollama`.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

[providers.ollama]
```

These provider IDs supply preset defaults. Set `kind`, `base_url` or
`api_key` to override the corresponding defaults where applicable.

| Preset ID | Kind | Default base URL | Key environment fallback |
| --- | --- | --- | --- |
| `anthropic` | `anthropic` | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `openai` | `openai` | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `google` | `google` | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` |
| `openrouter` | `openai` | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| `grok` | `openai` | `https://api.x.ai/v1` | `XAI_API_KEY` |
| `ollama` | `openai` | `http://127.0.0.1:11434/v1` | — |
| `lmstudio` | `openai` | `http://127.0.0.1:1234/v1` | — |

```sh
printf '%s\n' "$ANTHROPIC_API_KEY" | hya auth login anthropic --api-key-stdin
```

Saved API keys and OAuth credentials from `hya auth login` or `/key` live in data-root `auth.json`
(normally `$XDG_DATA_HOME/hya/auth.json`, mode `0600` on Unix) and always take
precedence over `api_key` in `models.toml`. A configured key can be a literal,
`"{env:VAR}"`, or `"{file:/path/to/key}"`.

### How Hya builds the model catalog

1. The embedded models.dev snapshot supplies baseline model metadata. With
   `catalog.models_dev = true`, the remote registry refresh uses the
   cache-root `models-registry.json` and `catalog.refresh_ttl_hours`. With a
   configured cloud provider, startup uses the cached metadata and refreshes a
   missing or expired cache in the background. The embedded snapshot supplies
   metadata while the cache is absent. Startup with only the local Ollama and
   LM Studio presets skips the synced registry. Run `hya model list --refresh`
   to update the registry and provider catalogs synchronously.
2. Provider discovery contributes model IDs and metadata. Hya caches it in
   `models-discovered/<provider>.json` under the cache root. Set
   `catalog.discover_local = false` to disable automatic local discovery.
3. Explicit `models.toml` entries override fields on matching models and can
   add IDs. Provider `include` and `exclude` globs filter discovered model
   rows while keeping explicit `models` entries intact. An explicit `cost`
   sets input, output, and optional cache pricing in USD per million tokens.
4. `[roles]` and `[categories]` in `config.toml` select ordered candidates
   from the resulting routes.

Opening `/model` without arguments refreshes the model list from the
attached backend, which reloads the active model declarations and cached
catalog. Edits to `models.toml` can appear without restarting `hya server`
(or run `hya server restart` after hand-editing `config.toml`).
Use `hya model list --refresh` to request fresh discovery.

### Compatibility for Chat Completions gateways

A provider `compat` table can adjust request fields for an OpenAI-compatible
endpoint. For a gateway that requires DeepSeek-style reasoning replay, add
the following to an existing `[providers.gateway]` declaration.

```toml
[providers.gateway.compat]
reasoning_field = "reasoning_content"
require_reasoning_replay = true
```

A model-level `compat` table can override provider defaults. See the
[configuration reference](../reference/configuration.md#provider-and-model-declarations-modelstoml)
for all fields.

For Kimi K3 over Chat Completions, select `--effort max` with
`--model local/moonshotai/Kimi-K3`. Hya sends `"reasoning_effort": "max"`,
which lets Kimi K3 use its native highest reasoning level. Hya also accepts
`xhigh` for this model and sends the same Kimi K3 request value.

---

## Where provider kinds come from

Hya registers provider kinds at startup. The core always registers `openai` (aliases `openai-compatible` and `openai-completion`). Every other kind, with its OAuth login and its model-list adapter, lives in an official provider bundle from the `providers` and `default` registry profiles (run `hya bundle install --profile providers -y` to install them) and loads when `bundles.builtin` in `config.toml` enables it:

| Bundle id | Kinds | OAuth type |
| --- | --- | --- |
| `hya/provider-anthropic` | `anthropic` | |
| `hya/provider-google` | `google` | |
| `hya/provider-openai` | `openai-response` | — |
| `hya/openai-oauth` | `openai-chatgpt` | `chatgpt-plan` |
| `hya/provider-grok` | `grok-build` | `grok-build` |

`profile = "full"` (the default) enables every installed provider bundle. `hya --bare` and `profile = "bare"` enable none, so only `openai` (and the offline `hya/offline` model) routes; list an id under `enable` to add its kinds back:

```toml
[bundles.builtin]
profile = "bare"
enable = ["hya/provider-anthropic"]
```

The `hya --bare` flag replaces the whole built-in selection, including
`enable`. Changes to the enabled provider bundles apply on the next start.
Saved OAuth credentials refresh through the bundle that registers their type.

### Unsupported providers

A provider is unsupported when its `kind` is unregistered or its saved OAuth
credential has an unsupported type. An unregistered per-model `kind` skips
the affected model while other servable models can still route. That happens when its provider bundle is disabled or its library is missing from the install. An unsupported provider gets no route and no models, but every other provider still works. Startup prints the reason on stderr and names the provider bundles that did not load, for example:

```text
hya: provider claude: kind `anthropic` is not provided by any enabled bundle (enabled kinds: openai, openai-compatible, openai-completion; provider bundles not loaded: hya/provider-anthropic (disabled), hya/provider-google (disabled), hya/provider-openai (disabled), hya/provider-grok (disabled))
```

`hya model list` does not list its models, and the `/v2` provider summary reports `result: unavailable` with that reason as its error. Enable the bundle that provides the kind (or reinstall, for a missing library), or change the `kind`, and restart.

Adding or editing a provider (`/key`, `hya provider add`, `PUT /v2/providers/{id}`) checks only the kind it writes: an unregistered kind is rejected, and other providers with unregistered kinds do not block the edit.

---

## Switching models and thinking effort

Inside a chat:

- **`/model`** opens a searchable model picker showing every provider and context window size. Press **Enter** to switch.
- **`/effort`** (or `/think`) adjusts how hard reasoning models think before answering (`none`, `low`, `medium`, `high`, `xhigh`, `max`, or `default`).

Hya **remembers** both choices! When you pick a model for `hya-main`, future `hya-main` chats start on that model automatically, and each model remembers your preferred thinking effort across sessions.

Want to assign different models to different built-in agents (for instance, a big reasoning model for planning and a fast model for file scouting)? Open **`/agent`**, highlight `hya-scout`, and press **`m`** to set its model and **`t`** to set its thinking effort.

You can also pass a one-time thinking suffix anywhere a model name is accepted, like `openai/gpt-5#high`.

---

## Automatic failover with model roles

Define an ordered list of candidates in `config.toml` to let Hya select a
working route and fall back when an eligible provider error occurs. For
example, with both providers configured, pin the main agent to `@smart`.

```toml
[roles]
smart = ["anthropic/claude-opus-4-6", "openai/gpt-5"]

[agents.hya-main]
model = "@smart"
```

Existing `[categories]` entries also supply candidates. A role with the same
name takes precedence. See the [configuration reference](../reference/configuration.md)
for role aliases, model fields, and retry settings.
