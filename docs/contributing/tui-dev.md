# TUI development loop

`bun run dev` in `packages/hya-tui` runs the TUI in the browser against a mock
backend (`packages/hya-tui/test/support/mockBackend.ts`) and restarts it as you
edit `packages/hya-tui/src/`. You need neither a `hya` binary nor a model
provider. To check the TUI against the real backend, use the `hya-tui-web`
command in `AGENTS.md`.

```sh
cd packages/hya-tui
bun run dev                                  # open http://127.0.0.1:7681/
bun run dev --bundle ../../../hya-bundles/bundles/builtin/workflow
bun run dev --terminal                       # run the TUI in this terminal instead
```

The mock backend listens on `--port` (default `7680`) and serves the `hya.v2`
routes the TUI uses. In browser mode, `packages/hya-tui-web` hosts the terminal
on `--tui-port` (default `--port + 1`, i.e., `7681`). Ctrl+C stops everything.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--terminal` | off | Run the TUI in this terminal instead of in the browser via `hya-tui-web`. |
| `--port N` | `7680` | Port of the mock backend HTTP server. |
| `--tui-port N` | `--port` + 1 | Port of the browser terminal served by `hya-tui-web`. |
| `--bundles DIR` | `hya-bundles/bundles` beside this checkout, if present | Load every bundle under `DIR` whose `bundle.yaml` has a `tui` section. |
| `--bundle DIR` | none | Load the bundle(s) under `DIR`. Repeatable; replaces the `--bundles` default. |
| `--dir DIR` | current directory | Working directory passed to the TUI and used as the mock project directory. |
| `--seed FILE` | none | Start the mock backend from the `FakeBackendSeed` that `FILE` exports as default: sessions, transcripts, extension state, and `onTurn` handlers for live turns. |

## What reloads

Editing any file under `packages/hya-tui/src/` restarts the TUI (debounced by
150 ms) against the running mock backend, keeping mock state intact.

## The mock backend

`FakeBackend` in `packages/hya-tui/test/support/mockBackend.ts` answers the
`hya.v2` routes the TUI uses, including `POST /v2/tui-hydrate` and event
streams. It starts with a project at `--dir` and replies to prompts with
`(mock reply) <your text>`.

## In UI tests

UI tests in `packages/hya-tui/test` use the same `FakeBackend` via
`packages/hya-tui/test/support/appHarness.tsx`.
`renderApp(...)` mounts the TUI in memory with `testRender`, supports custom
`FakeBackend` seeds, bundle API mocks (`backend.mockBundleApi(...)`), and
extension state updates (`backend.setExtensionState(...)`).
