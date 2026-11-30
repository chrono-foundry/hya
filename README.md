<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/hya-logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/hya-logo-light.svg">
    <img src="docs/assets/hya-logo-light.svg" alt="Hya" width="300">
  </picture>
  <br>
  <strong>Disciplined context, verified multi-agent execution, modular to the core.</strong>
</p>

<p align="center">
  <a href="https://chrono-foundry.github.io/hya/docs/">Docs</a> ·
  <a href="docs/getting-started/quickstart.md">Quick Start</a> ·
  <a href="#install">Install</a> ·
  <a href="#license">License</a>
</p>

---

**Hya** (`hya`) is an open-source multi-agent coding runtime written in Rust,
built for long-horizon engineering.

- **Disciplined context.** Context changes only through three explicit edits:
  what tools observe, what the model says, and rewrites that free space. When
  the window fills up, `hya` compacts step by step and preserves your prompts
  and goals word for word. → [Kernel](docs/architecture/kernel-and-context.md) · [Compaction](docs/guide/context-and-memory.md)
- **Verification-guided multi-agent execution.** Spawn subagents that pass on
  concise handoff notes instead of full transcripts, coordinate over channels,
  and run durable [Workflows](docs/guide/workflows.md) where independent
  evaluators and verifiers—never workers grading their own work—govern
  completion. → [Subagents](docs/architecture/engine-and-subagents.md)
- **Modular to the core.** Start from the minimal `hya-bare` 3-primitive kernel
  and compose capabilities through `.hyabundle` packages, Native ABI v2
  extensions, MCP servers, and `@hya/tui-sdk` panes. → [Bundles](docs/extend/bundles.md)
- **Wherever you work.** Terminal TUI and browser WebUI side by side, editor
  integration over [ACP](docs/guide/editor-integration.md), one `hya.v2` API for
  every client, end-to-end encrypted remote access, and providers from OpenAI,
  Anthropic, Google Gemini, and Grok—plus offline execution with no API key.

## Install

```sh
curl -fsSL https://hya.ed-aisys.com/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"   # if not already on PATH
hya                                    # Terminal TUI here + WebUI on http://127.0.0.1:3250
```

Add a model provider with `hya provider add` (or `/key` inside the TUI). See
[Quick Start](docs/getting-started/quickstart.md) for providers, source builds, and
headless runs, [Install & Update](docs/getting-started/installation.md) for updates and version
pinning, and [WSL 2](docs/getting-started/installation.md#windows-wsl-2) for Windows.

## Documentation

Everything else lives on the [documentation site](https://chrono-foundry.github.io/hya/docs/)
and in [`docs/`](docs/README.md).

## Status

`hya` is under active development (unified version `0.53.0`, minimum compatible
backend `0.53.0` for remote/daemon connections).

## License

Licensed under either `MIT` or `Apache-2.0` at your option. See the repository
license files and [`THIRD_PARTY_NOTICES`](THIRD_PARTY_NOTICES).
