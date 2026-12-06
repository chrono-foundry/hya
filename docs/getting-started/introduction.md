# What is Hya?

Hya is an open-source AI coding assistant that runs locally on your computer. Open `hya` in any project folder and ask in plain English to explore unfamiliar code, fix bugs, write new features, or run tests—while keeping full visibility and control over every file edit and shell command.

## Local-first and private by design

You do not need a Hya account, and none of your code or prompts pass through a middleman cloud service:

- **Direct to your chosen models.** Connect your own API keys or OAuth subscriptions for Anthropic, OpenAI, Google Gemini, xAI Grok, OpenRouter, or local servers such as Ollama and vLLM (see [Models & Authentication](../guide/models-and-auth.md)).
- **Stored on your machine.** Every chat, tool run, and snapshot lives in a local SQLite event log (`sessions.db`), so your history stays durable and inspectable offline.
- **Ready to try before adding keys.** Out of the box, Hya boots into **`hya/offline`**, a built-in local echo model. You can install Hya, launch the app, and try commands and menus right away before configuring any credentials.

## Terminal and browser, backed by one local server

When you run `hya` in a project directory, two interfaces open against the same local background daemon (`hya server`):

1. **Terminal TUI** right inside your terminal window.
2. **Browser WebUI** at `http://127.0.0.1:3250`, rendering the exact same interactive interface in a browser tab.

Because the daemon owns your active session rather than the terminal window, both views stay synchronized in real time. Close your terminal tab by accident—or detach with `Ctrl+D`—and long-running work keeps going in the background until you reattach. You can even connect from another laptop over an end-to-end encrypted `hya://` link ([Background Daemon & Remote Relay](../advanced/daemon-and-relay.md)).

![Hya Architecture](../assets/hya-architecture.svg)

## What makes Hya different in daily work

- **Explicit safety and instant `/undo`.** Hya guards project boundaries via `permissions.toml`, asks before running unfamiliar commands, and lets you rewind both a chat turn *and* its disk edits in one `/undo` command ([Projects & Permissions](../guide/projects-and-permissions.md)).
- **Built for long tasks.** When conversations grow large, Hya automatically compacts stale tool output at 80% capacity while keeping your prompts and active todos intact ([Context & Memory](../guide/context-and-memory.md)).
- **Subagents and verified autopilot.** Spin up isolated helper agents for parallel research ([Subagents & Workflows](../guide/subagents-and-workflows.md)), or run unattended loops where an independent evaluator or shell test decides when the job is truly done ([Headless & Automation](../advanced/automation.md)).
- **Modular from bare core to full bundles.** Run a minimal 8-tool core with `--bare`, or compose `.hyabundle` packages, Skills, MCP servers, and custom UI panels ([Profiles & Bundles](../advanced/profiles-and-bundles.md)).

## Ways to run Hya

| Goal | Command |
| --- | --- |
| Interactive coding in your terminal and browser (`http://127.0.0.1:3250`) | `hya` |
| Use Hya inside Zed or another ACP v1 code editor | `hya acp` ([Editor Integration](../guide/editor-integration.md)) |
| Run one prompt from a script, pipe, or CI job and exit | `hya exec "summarize recent changes"` |
| Work iteratively until an independent judge confirms completion | `hya goal "add unit tests for auth and pass cargo test"` |
| Repeat until a shell check (tests, typecheck, or linter) passes | `hya loop --target "fix all lint errors" --until "npm run lint"` |

## Next steps

1. **[Installation](installation.md)** — Install Hya in one command on Linux, macOS, or Windows (WSL 2).
2. **[5-Minute Quickstart](quickstart.md)** — Connect a model, edit a file with `@file`, approve prompts, and try `/diff` and `/undo`.
