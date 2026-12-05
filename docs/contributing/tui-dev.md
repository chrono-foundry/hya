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
bun run dev --scenario tool-cards            # start in a scenario
```

The page shows the TUI on the left. On the right are the running
[scenario](#scenarios) with its actions and timeline, the open session, every
loaded bundle TUI with its digest or load error, the open session's bundle
state, and a live log of the TUI's requests and of scenario events. The
[gallery](#gallery) shows every scenario at several widths. Ctrl+C in the terminal stops everything. With
`--terminal` the TUI runs in the terminal you started it from, the page shows
only the panel, and quitting the TUI stops everything.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--terminal` | off | Run the TUI in this terminal instead of on the page. |
| `--scenario NAME` | `empty` | Start in this scenario. The page switches scenarios while the TUI runs. |
| `--proxy URL` | off | Send the TUI's requests to the hya server at `URL` instead of the mock, to [record](#recording-a-real-server) what it shows. Cannot be combined with `--scenario`. |
| `--port N` | `7680` | Port of the page and the mock backend; with `--terminal`, `0` picks a free port. |
| `--tui-port N` | `--port` + 1 | Port of the terminal page shown in the iframe. |
| `--bundles DIR` | `hya-bundles/bundles` beside this checkout, if present | Load every bundle under `DIR` whose `bundle.yaml` has a `tui` section. |
| `--bundle DIR` | none | Load the bundles under `DIR`. Repeatable; replaces the `--bundles` default. |
| `--dir DIR` | current directory | The TUI's working directory, and the project directory of the mock session. |

## What reloads

| You edit | What happens |
| --- | --- |
| `packages/hya-tui/src/**` or `packages/hya-tui-sdk/src/**` | The TUI restarts and reopens the session it had open, in about a second. The unsent draft and the view state are lost; mock state is kept. If the edit makes the TUI crash, the error stays on screen and the next save starts it again. |
| The scenario picker on the page | The mock backend starts over in the picked scenario, and the TUI restarts into it. |
| A file in a loaded bundle's folder | The bundle is read again. If its digest changed, the TUI reloads that extension in place. A broken bundle (for example a bad `bundle.yaml`) shows its error on the page, and its extension is unloaded until a save fixes it. |

## The mock backend

The mock backend lives in `packages/hya-tui/dev/mock/` and answers the hya.v2
routes the TUI uses, including the `POST /v2/tui-hydrate` startup call and the
event streams. It starts with an empty project at `--dir`. Unless a scenario
answers prompts itself, a message you send gets the reply
`(mock reply) <your text>`. While a reply is running, a new prompt gets
`409 session_busy`, as on the real server.

The official bundles' HTTP APIs have default mocks in
`dev/mock/officialBundles.ts`: `hya/agent-channels`, `hya/multi-agent`,
`hya/workflow`, and `hya/workspace-files`. A call to any other bundle API
route answers `404` with a message naming the bundle, method, and path. A
scenario's `mocks` add or replace routes.

## Scenarios

A scenario is a named mock world: what the backend holds, how it answers
prompts, and what can happen next. Built-in scenarios live in
`packages/hya-tui/dev/scenarios/`:

| Scenario | What it shows |
| --- | --- |
| `empty` | No sessions; the first prompt creates one. |
| `chat-streaming` | Replies with reasoning, streamed a few characters at a time. |
| `tool-cards` | Finished, failed, and running tool calls. |
| `permission-ask` | Permission asks and questions, from prompts and actions. |
| `long-transcript` | 400 messages, for scrolling and paging. |
| `reconnect` | A server that drops, slows down, stops, and fails requests. |
| `subagents` | `hya/multi-agent` members and child sessions, and an inbox. |
| `workflow-running` | A `hya/workflow` run moving through its stages. |
| `plan` | The `hya/plan` badge and plan tool cards. |
| `agent-channels` | `hya/agent-channels` mail and the unread badge. |

Bundle scenarios list the bundles they need. When one of them is not loaded,
the page says so.

A bundle can carry its own scenarios as `tui/*.scenario.ts` files in its
folder. They appear on the page as `<bundle id>:<name>`. Such a file imports
`defineScenario` from `@hya/tui-dev`, and the dev tool resolves that package,
and `@hya/tui-sdk`, to this checkout. A file that fails to load is listed on
the page with its error.

A scenario file default-exports one scenario or an array of them:

```ts
import { defineScenario } from "@hya/tui-dev"

export default defineScenario({
  name: "review-queue",                      // lowercase words joined by "-"
  description: "Three reviews waiting",
  bundles: ["acme/reviews"],                 // the bundle TUIs it is about
  seed: { sessions: [{ id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] },
  mocks: {
    "acme/reviews": {
      api: { "GET /queue": { items: [{ id: 1, title: "Fix the loader" }] } },  // a body, or (call, backend) => body
      state: { hysec_1: { pending: 3 } },                                      // extension state per session
    },
  },
  async onPrompt(ctx, prompt) {
    await ctx.toolCall("bash", { command: "make test" }, { runMs: 800, output: { stdout: "ok" } })
    await ctx.streamReply(`Done: ${prompt.text}`)
  },
  actions: {
    "Approve one": (ctx) => ctx.backend.setExtensionState("hysec_1", "acme/reviews", { pending: 2 }),
  },
  timeline: [{ label: "Server drops", delayMs: 2000, run: (ctx) => ctx.disconnect(3000) }],
})
```

Loading checks every field and reports each problem as
`<file>: <field>: <problem>`. Every field except `name` and `description` is
optional:

| Field | Type | Meaning |
| --- | --- | --- |
| `name` | string | Lowercase words joined by `-`. A bundle's scenarios get the ID `<bundle id>:<name>`. |
| `description` | string | Shown on the page and in the gallery. |
| `seed` | `FakeBackendSeed` | What the mock holds at the start: sessions, messages, models, agents, todos, asks, and more (`dev/mock/backend.ts`). |
| `bundles` | bundle IDs | The bundle TUIs the scenario is about. The page warns when one is not loaded; `renderApp` loads them from the test fixtures. |
| `mocks[id].api` | `{ "<METHOD> /path": body or handler }` | Bundle API routes, replacing the official defaults route by route. A handler gets `(call, backend)`, where `call` has `method`, `path`, `query`, `body`, and `session` for session-scoped calls. It returns the body or a `Response`. |
| `mocks[id].state` | `{ [sessionId]: state }` | The bundle's extension state per seeded session. |
| `onPrompt(ctx, prompt)` | function | Answers every prompt, `/command`, and `!shell` instead of the echo reply. `prompt` has `session`, `turn`, and `text`. The turn stays busy until a reply finishes with a reason other than `FINISH_REASON_TOOL_CALLS`. |
| `actions` | `{ [label]: (ctx) => … }` | Buttons on the page. |
| `timeline` | `{ label, delayMs?, run(ctx) }[]` | Steps that **Play** runs in order, waiting `delayMs` before each one. **Step** runs the next one now. |

`ctx` is a `ScenarioContext` (`dev/scenarioContext.ts`). In `onPrompt`, its
helpers act on the prompt's session. In actions and timeline steps, they act
on the session the TUI last prompted, or else the newest session. Pass
`{ session }` to choose another one. When the TUI cancels a turn, the turn's
handler stops at its next helper call, as the real server stops the turn.

| Helper | What the TUI sees |
| --- | --- |
| `streamReply(text, { chunk, delayMs, reasoning, finish })` | An assistant message streamed in chunks. A `finish` other than `FINISH_REASON_TOOL_CALLS` ends the turn. |
| `toolCall(tool, input, { runMs, output, error })` | A tool card running for `runMs`, then done, or failed with `error`. The turn goes on. |
| `askPermission({ resource, tool, title, options })` | A permission ask. Resolves with the answer. |
| `askQuestion(title, options)` | A question. Resolves with the answer. |
| `setLatency(ms)` | Every request delayed by `ms`. |
| `failRoute(match, status, times?)` | Requests matching `match` (a substring of `METHOD /path?query`, or a pattern) answered with `status`. |
| `disconnect(ms)` | Streams dropped and requests refused for `ms`. Over HTTP, a refused request is a `502`. |
| `serverShutdown(reason)` | A `serverStopping` frame, as from `hya server stop`. The server stays down until `restore()`. |
| `restore()` | Latency, failing routes, and downtime cleared. |

`ctx.backend` is the `FakeBackend` itself, for anything else.

## Gallery

The gallery shows every loaded scenario at 80, 120, and 160 columns, 40 rows
high. Each scenario appears once when its newest session opens, then again
after each timeline step. Open it with the **Gallery** link on the page, or
at `/__dev/gallery/`. The first visit renders it, in about 20 seconds for the
built-in scenarios. After that it renders again whenever a file under
`packages/hya-tui/src`, `packages/hya-tui/dev`, or a loaded bundle changes,
and the open page reloads when the new gallery is ready.

Each scenario and width also has a plain-text file, `<scenario>.w<width>.txt`,
with one block per checkpoint. Read these to check a layout without a browser.
The dev server serves them at `/__dev/gallery/<file>`. `bun run dev` prints
the folder they are in. To render without the dev server:

```sh
bun dev/gallery.ts --out /tmp/gallery --bundle ../../../hya-bundles/bundles --scenario tool-cards
```

`--scenario` is repeatable; without it, every scenario is rendered. The
gallery runs the App in memory (`renderApp`), not in a terminal, with every
loaded bundle TUI. It does not run actions, prompts, or commands, so a pane
that only a command opens, such as `/subagents`, is not in it. Gallery files
are never committed.

## Recording a real server

When the mock drifts from what the server really sends, record the real
thing:

```sh
hya server run --bind 127.0.0.1:7700        # in the project to record, in another terminal
bun run dev --proxy http://127.0.0.1:7700 --dir /path/to/that/project
```

The TUI now talks to that server. Open the sessions you want to keep, type
a name on the page, and choose **Save as scenario**. The dev tool then reads
these from the server:

- the sessions the TUI opened, with their parent and subagent sessions, and
  their messages and todos;
- pending asks;
- the model, agent, provider, command, skill, and permission-mode catalogs;
- the Git branch;
- the latest answer to every bundle API `GET` the TUI made.

It writes `<name>.json`, and a `<name>.scenario.ts` that loads it, to
a `recorded/` folder in `packages/hya-tui/dev/scenarios/`, which the tool
creates. Replay it offline:

```sh
bun run dev --scenario <name> --dir /path/to/that/project
```

The recorded sessions move into the mock's one project, which is rooted at
`--dir` and named after it. A replay therefore shows the same screen as the
real server when the bundle TUIs and `--dir` match those of the recording.
Git ignores `recorded/`, because a recording holds real paths and session
content. To share one, check its content, move both files into
`dev/scenarios/` or a bundle's `tui/` folder, and fix the import in the
`.scenario.ts`.

## In UI tests

UI tests in `packages/hya-tui/test` use the same `FakeBackend`.
`renderApp({ scenario })` starts the App in a scenario, loads the bundles it
lists from `test/fixtures/registry-bundles`, and exposes its context as
`app.scenario`. Without a scenario, register a bundle API mock with
`backend.mockBundleApi(bundleId, { "GET /path": (call, backend) => body })`,
and push extension state with
`backend.setExtensionState(sessionId, bundleId, state)`.

`test/fixtures/registry-bundles` holds copies of the official bundles whose
TUIs the tests load. Each copy is the bundle's `bundle.yaml` and the assets it
lists. Refresh them after a bundle TUI changes in hya-bundles:

```sh
bun run dev sync-fixtures                    # from hya-bundles beside this checkout
bun run dev sync-fixtures --bundles DIR      # or from DIR
```

It prints the hya-bundles commit it copied from, so pull that checkout first.
To add a fixture, create an empty folder `<name>` for the bundle `hya/<name>`
and run the command.
