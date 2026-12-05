# TUI development loop

`bun run dev` in `packages/hya-tui` runs the TUI in the browser against a mock
backend and reloads it as you edit. You need neither a `hya` binary nor a model
provider. Use it to iterate on TUI code and on bundle TUI extensions. To check
the TUI against the real backend, use the `hya-tui-web` command in `AGENTS.md`.

```sh
cd packages/hya-tui
bun run dev                                  # open http://127.0.0.1:7680/
bun run dev --bundle ../../../hya-bundles/bundles/builtin/workflow
bun run dev --terminal                       # the TUI in this terminal instead
```

The page shows the TUI on the left. On the right are the open session, every
loaded bundle TUI with its digest or load error, and a live log of the TUI's
requests to the mock backend. Ctrl+C in the terminal stops everything. With
`--terminal` the TUI runs in the terminal you started it from, the page shows
only the panel, and quitting the TUI stops everything.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--terminal` | off | Run the TUI in this terminal instead of on the page. |
| `--port N` | `7680` | Port of the page and the mock backend; with `--terminal`, `0` picks a free port. |
| `--tui-port N` | `--port` + 1 | Port of the terminal page shown in the iframe. |
| `--bundles DIR` | `hya-bundles/bundles` beside this checkout, if present | Load every bundle under `DIR` whose `bundle.yaml` has a `tui` section. |
| `--bundle DIR` | none | Load the bundles under `DIR`. Repeatable; replaces the `--bundles` default. |
| `--dir DIR` | current directory | The TUI's working directory, and the project directory of the mock session. |

## What reloads

| You edit | What happens |
| --- | --- |
| `packages/hya-tui/src/**` or `packages/hya-tui-sdk/src/**` | The TUI restarts and reopens the session it had open, in about a second. The unsent draft and the view state are lost; mock state is kept. If the edit makes the TUI crash, the error stays on screen and the next save starts it again. |
| A file in a loaded bundle's folder | The bundle is read again. If its digest changed, the TUI reloads that extension in place. A broken bundle (for example a bad `bundle.yaml`) shows its error on the page, and its extension is unloaded until a save fixes it. |

## The mock backend

The mock backend lives in `packages/hya-tui/dev/mock/` and answers the hya.v2
routes the TUI uses, including the `POST /v2/tui-hydrate` startup call and the
event streams. It starts with an empty project at `--dir` and one session. A
message you send gets the reply `(mock reply) <your text>`.

The official bundles' HTTP APIs have default mocks in
`dev/mock/officialBundles.ts`: `hya/agent-channels`, `hya/multi-agent`,
`hya/workflow`, and `hya/workspace-files`. A call to any other bundle API
route answers `404` with a message naming the bundle, method, and path.

UI tests in `packages/hya-tui/test` use the same `FakeBackend`. Register a
bundle API mock there with `backend.mockBundleApi(bundleId, { "GET /path":
(call, backend) => body })`, and push extension state with
`backend.setExtensionState(sessionId, bundleId, state)`.
