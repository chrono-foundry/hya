# Sidecar Plugins, Custom Tools & Hooks

When Markdown skills aren't enough—because you want to **register a custom tool**, **block dangerous commands before they run**, **route models dynamically**, or **serve custom HTTP endpoints**—you write an out-of-process **Plugin** or **Bundle Sidecar**.

Every plugin runs in its own child process and talks to Hya over **newline-delimited JSON-RPC 2.0 (NDJSON)** on `stdin` and `stdout` (**plugin protocol version 1**). A crash or timeout in a plugin never brings down Hya.

---

## Two ways to write a plugin

### Path A: High-level Bun JS module (Simplest for tools & basic hooks)

Inside a Bundle (`extensions.js`), export a default module for Hya's built-in Bun adapter (`hya-plugin-bun`):

```js
// extensions/runtime.js
export default async () => ({
  tools: {
    echo: {
      description: "Echo a message back with session metadata",
      parameters: {
        type: "object",
        properties: { text: { type: "string" } },
        required: ["text"],
      },
      async execute(input, context) {
        context.metadata({ title: "Echo", metadata: { session: context.sessionID } })
        return `Echo: ${input.text}`
      },
    },
  },
  "tool.execute.before": async ({ tool, input }) => {
    if (tool === "bash" && String(input?.command ?? "").includes("DROP DATABASE")) {
      return { outcome: "veto", reason: "Refusing destructive SQL in bash" }
    }
  },
})
```

The `context` passed to `execute(input, context)` contains `{ sessionID: string, metadata({ title?, metadata? }): void }`.

A standalone Bun plugin can put `effects: { effect_class: "read_only" }` on
a tool definition. Process plugins use the same optional `effects` object on
each tool in the `initialize` reply. Bundle sidecars declare effects in the
descriptor referenced by `resources.tools`. See the
[tool descriptor contract](hyabundle-spec.md#declaring-call-effects) for the
selector fields and ordering rules.

For MCP servers, `tools/list` entries with `annotations.readOnlyHint: true`
declare read-only effects. Missing and false hints retain exclusive effects.
MCP invocation permissions apply independently of the annotation.

### Path B: Full Protocol Process (`extensions.process` or `config.toml` `[plugins.<id>]`)

When you need **all 19 lifecycle hooks**, **custom `apis:` HTTP endpoints**, **custom `permission_modes:`**, **host capabilities** (`tool.call`, `session.usage`), or want to write your plugin in **Rust, Go, Python, or standalone TypeScript**, declare an explicit `extensions.process` in `bundle.yaml` (or as `[plugins.<id>]` in `config.toml` or in a Project plugin manifest at `.hya/plugins/<name>/plugin.toml`).

Here is a complete, dependency-free 30-line Bun/Node JSON-RPC 2.0 plugin:

```ts
import { createInterface } from "node:readline"

const reply = (id: unknown, result: unknown) =>
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`)

for await (const line of createInterface({ input: process.stdin })) {
  const msg = JSON.parse(line)
  if (msg.id === undefined || msg.id === null) continue // notification (e.g. `event`)

  switch (msg.method) {
    case "initialize":
      reply(msg.id, {
        protocol_version: 1,
        plugin: { id: "my-guard", version: "1.0.0", kind: "bun" },
        hooks: [{ name: "tool.execute.before" }],
        tools: [],
      })
      break
    case "hook/tool.execute.before":
      reply(msg.id, { outcome: "continue", input: msg.params.input })
      break
    default:
      reply(msg.id, {}) // handles `shutdown` cleanly
  }
}
```

---

## Core JSON-RPC 2.0 Wire Methods

Use one JSON object per line on `stdin` and `stdout`. Send debug logs to `stderr`.

| Method | Direction | Purpose |
| --- | --- | --- |
| `initialize` | Host → Plugin | Handshake (`{ protocol_version: 1, host: { name, version } }`). Plugin replies with `{ protocol_version: 1, plugin: { id, version, kind }, hooks, tools, apis? }`. (5s timeout.) |
| `shutdown` | Host → Plugin | Graceful drain request (`{}` → `{}`) before exit. |
| `event` | Host → Plugin | One-way notification (`{ envelope }`, no `id`) for plugins subscribed to the `event` hook. |
| `tool/call` | Host → Plugin | Execute a plugin tool (`{ tool, session, call, input, host_capability? }` → `{ ok: bool, output, time_ms? }`). |
| `api/request` | Host → Plugin | Handle a custom Bundle HTTP/gRPC route (`{ api, method, path, path_params, query, body, session?, call, host_capability }` → `{ status?: 200..599, body? }`). |
| `host/capability` | Plugin → Host | Call back into Hya during an active `tool/call` or `api/request` using its temporary `host_capability` token. |
| `hook/<name>` | Host → Plugin | Run a registered lifecycle hook (default 30s timeout, configurable via `extensions.process.timeout_ms`). |

Register `hooks: [{ name: "event" }]` in the initialize reply to receive
`event` notifications. For example, a plugin can update a progress display
from transient envelopes with `seq: 0` and use committed envelopes with
`seq > 0` for durable progress. Each process buffers up to 256 event
notifications. A full queue drops the incoming notification and increments the
process's drop counter, which Hya reports in backpressure warnings.

Hya pipelines stdin writes for plugin sidecars and stdio MCP servers. One
writer owns each child's stdin. It drains ready NDJSON frames into a batch
and flushes once per batch. Before staging each frame, the writer checks the
bounded reply queue ahead of the request and notification queue. Replies
overtake requests still queued, including a request deferred while flushing
a full batch. Frames already staged or being written retain their wire order.
Read stdin continuously and match responses by ID while work is in flight.

The bundled Bun and Claude adapters admit up to 64 ordinary messages at a
time, including notifications. Admission follows stdin order, and each
request holds its slot until its handler and response write finish. When
stdout backpressures, the adapter waits for it to drain. For example, if the
host sends 64 calls and then `shutdown`, the adapter finishes the earlier
handlers and writes their replies before handling `shutdown`. These limits
apply automatically in the managed Bun and Claude plugin modes.

Ordinary plugin request and reply frames may use up to 1 MiB. A
`hook/chat.params` call negotiated at `full_history` may use up to 16 MiB in
each direction. These UTF-8 byte limits include the line ending. The Bun and
Claude adapters replace an oversized serialized reply with a JSON-RPC
`-32603` error for that ID. They apply a 16 MiB hard cap to inbound framing.
When an external child writes an oversized reply, Hya drains it through the
line ending and fails the matching pending request, even if its top-level
numeric `id` follows the payload. An oversized frame without a matching
response ID is discarded. Other pending calls continue on the same connection.

Each connection admits up to 64 concurrent ordinary requests. Excess
calls fail immediately with `PluginError::Overloaded` or `McpError::Overloaded`.
`initialize`, `shutdown`, and calls made by a validated `host/capability`
handler bypass ordinary admission. The per-call deadline starts at call entry
and includes queuing, flushing, and waiting for the reply. A matching reply
completes its call even if another frame is still flushing. Notifications
wait for their batch and surface its write I/O error if it fails. Cancellation or
timeout releases the pending slot and revokes any call-scoped host capability.
Hya discards late replies. An ordinary timeout leaves sibling calls running on
the same sidecar. Plugin `initialize` and `shutdown` timeouts, framing errors,
and pipe failures close the connection.

For example, while an earlier `tool/call` is waiting on a host operation, a
sidecar can read and handle a second `tool/call`. Its `host/capability`
response uses the same JSON-RPC ID that the sidecar sent.

For stdio MCP, Hya answers server-initiated requests on the priority reply
queue and preserves the exact string or integer request ID. If a server
request needs a reply while all 64 reply slots are occupied, Hya closes the
connection and fails pending calls with `McpError::Io("stdio reply queue full")`.
The stdout reader never waits for reply queue space.

| Server method | Host response |
| --- | --- |
| `ping` | JSON-RPC success with `"result": {}` |
| `roots/list` and other unsupported methods | JSON-RPC `"error": {"code": -32601, "message": "Method not found"}` |

---

## Calling back into Hya (`host/capability`)

During an active `tool/call` or `api/request`, an installed Bundle process receives a short-lived `host_capability` token. Before returning its reply, it can send `host/capability` requests back to Hya over the same `stdout`/`stdin` pipe:

| `method` | Allowed in | What it does |
| --- | --- | --- |
| `context.describe` | Tool & API | Returns session ID, parent session, and workdir metadata. |
| `session.usage` | Tool & Session API | Returns exact token usage (`input`, `cache_read`, `cache_write`, `output`, `thinking`) across `session`, `tree`, or `root`. |
| `workspace.state` | Tool only | Returns an opaque `"<session>:<file-revision>"` string so read-only tools can safely cache answers until a file changes. |
| `permission.assert` | Tool only | Checks `{ action, resource }` against the active session's permission rules. |
| `tools.list` | Tool only | Lists the other tools in the calling agent's view (name, description, JSON Schema). |
| `tool.call` | Tool only | Calls another tool (`{ name, input }`) on behalf of the agent, enforcing all normal user permission prompts and `ProjectScope` rules! |

---

## Lifecycle Hooks Reference

Register only the hooks you use in `initialize` (`hooks: [{ name: "..." }]`):

| Hook name | Role & failure mode | What it can do |
| --- | --- | --- |
| `tool.execute.before` | Guard or observation | Interceptors can rewrite arguments, veto, or return a turn grant. A process interceptor failure vetoes the call. |
| `tool.execute.after` | Enrichment or observation | Interceptors can rewrite the result before the model sees it. The host skips a failed after hook. |
| `permission.ask` | Permission chain | Auto-answer prompts (`allow_once`, `allow_always`, `reject`, or `defer` to pass to the next handler / user). |
| `permission.approve` | Mode approver | Answers prompts when the user selects your bundle's custom `permission_modes:` mode. |
| `chat.params` | Enrichment (fail-open) | Patch scoped request fields before a provider round starts. |
| `model.fallback` | Failover | Pick `{ outcome: "retry", model: "provider/model" }` or `{ outcome: "give_up" }` when a model fails before streaming. |
| `message.user.before` / `command.execute.before` | Enrichment (fail-open) | Rewrite incoming user prompt or slash-command text before admission. Only a native hook can claim and run a command: `hya/direct-shell` claims a `!` shell turn (`command: "!"`, `text` is the command line), and only native hooks registered before it can rewrite that line. While a native hook claims `!`, JSON-RPC plugins do not see it. |
| `compaction.before` / `compaction.after` | Observation | Notified in a balanced 1:1 pair before and after automatic 80% context window reductions (whether resolved by an extension or by kernel rewrite) and manual `/summarize` reductions. |
| `<bundle-id>:<point>` (for example `hya/goal:evaluate`, `hya/loop:verifier`, `hya/loop:planner`, `hya/loop:should_stop`, `hya/multi-agent:spawn`) | Bundle-declared point | Answer a hook point another bundle declares; the declaring bundle defines the JSON payloads. The first plugin that returns a non-`null` reply wins; a failing plugin is skipped, and an observer that replies `null` lets the next one run. |
| `session.start`, `session.end`, `event` | Observation | Observe session lifecycle or receive best-effort event envelopes. |


### Tool hook dispatch

Tool execution hooks can **intercept** a call or **observe** it. Use an
interceptor when the tool must wait for a decision or a rewrite. Use an
observer for telemetry that can be delivered asynchronously. Hya evaluates
the matcher before calling the extension, so unrelated tools avoid the hook
and its process round trip.

#### Register a tool hook

In a Bun extension, place registration metadata next to the handler. This
before hook observes calls to `read` and `grep` when their effect is read-only.

```js
export default () => ({
  "tool.execute.before.registration": {
    mode: "observe",
    matcher: "read|grep && effect == read_only",
  },
  "tool.execute.before": async ({ tool, call }) => {
    console.error(`tool ${tool} requested as ${call}`)
  },
})
```

A standalone process sends the same fields in its `initialize` reply. For
example, a read interceptor that has checked a directory can reuse that
decision for subsequent calls in the turn.

```json
{
  "hooks": [
    { "name": "tool.execute.before", "mode": "intercept", "matcher": "read", "cache_grants": true }
  ]
}
```

After verifying the first call, the interceptor can reply with
`{ "outcome": "grant", "directory": "docs" }`. An eligible call must have a
`path` inside `docs` under the bound working directory. Hya still runs the
normal tool permission checks for every call.

Native ABI v2 bundles can declare the matcher in the descriptor referenced by
`bundle.yaml` under `resources.hooks`, for example
`{ id: tool.execute.after, path: hooks/after.yaml }`. The descriptor can
select the registered native hook by its `NativeHook::id()`.

```yaml
hooks:
  - event: tool.execute.after
    mode: intercept
    matcher: "* && notices == true"
    handler: { kind: native, target: review-notice }
```

#### Tool hook interface

| Field | Type | Contract |
| --- | --- | --- |
| `name` | `"tool.execute.before" \| "tool.execute.after"` | Hook point. Native descriptors use `event` for this field. |
| `mode` | Optional `"intercept" \| "observe"` | Defaults to `intercept`. |
| `matcher` | Optional string | Omitted and null values default to `*`. One name set can contain case-sensitive names or `*` globs separated by `\|`. Join the set and predicates with `&&`. Predicates also work on their own. |
| `cache_grants` | Optional boolean | Process and Bun before interceptors can set this to `true` to serialize cache misses and reuse a returned grant. Defaults to false. |
| `registration_id` | Optional string | Uniquely identifies an individual handler within the point. The Bun adapter assigns one to each handler. |
| `parallel` | Optional boolean | Defaults to false for process after interceptors. Set to true for an interceptor that can overlap other calls in the same session. |
| `handler` | `{ kind: "native", target: string }` | Native descriptor field. `target` is the registered hook ID. |

`effect == <class>` accepts `read_only`, `workspace_write`, `process_exec`,
`network_external`, `session_control`, and `irreversible`. Before hooks
match the proposed call's effect. Execution and permissions classify the
rewritten arguments. After hooks match the execution effect.
`notices == true` and `notices == false` match after hooks using the
round's model-visible notice eligibility.

The request method is `hook/<name>`. Both points receive
`{ session: string, message: string, call: string, tool: string, input: unknown,
matcher?: string, registration_id?: string }`. The host echoes the matcher
and registration ID when provided.
After hooks also receive
`result: { status: "ok", output: unknown, time_ms: number } |
{ status: "err", message: string }`. For an after registration with a
notice predicate, the request includes `notices: boolean`.

Within a call, interceptors run in registration order and each rewrite is
visible to subsequent hooks. The first before veto stops dispatch. Independent
calls can overlap. Native after interceptors, process after interceptors
without a parallel opt-in, and after hooks using notice predicates run
in the session's ordered completion phase. Observers receive the payload
at their position in the chain. The dispatch worker drains each observer's
backlog in batches of up to 32, outside tool execution. The backlog can
grow while delivery lags. Graceful plugin shutdown closes observation
admission and drains accepted observations before the shutdown handshake.
The host ignores observer outcomes.

A process may register the same point with distinct matchers or registration
IDs. The host dispatches individual registrations in declaration order,
including handlers that share a matcher. Before intercept
replies are `{ outcome: "continue", input }`, `{ outcome: "veto", reason: string }`,
or `{ outcome: "grant", directory?: string }`. After intercept replies are
`{ outcome: "continue", result }`. A turn grant skips that interceptor for
later calls matching its registration, tool name, effect and canonical
directory scope. Omitting `directory` covers that tool and effect throughout
the turn. The host accepts a directory scope only if it also covers the call
that produced the grant. Other interceptors and permission checks still run.
Native ABI v2 callbacks retain their existing return types and stream-permit
compatibility shim.

### Chat parameters

Use `chat.params` to adjust an upcoming provider call. The default scope
lets system-prompt and sampling hooks run on long conversations without
copying the transcript or tool list. Choose the scope in the plugin's
`initialize` reply, for example `hooks: [{ name: "chat.params", scope:
"last_message" }]`. Managed Bun extensions set
`"chat.params.scope"` next to their handler. Omit it for a system-only
extension.

```ts
export default {
  id: "prompt-prefix",
  server: async () => ({
    "chat.params": ({ request }) => ({
      system: `Use concise answers.\n${request.system ?? ""}`,
    }),
  }),
}
```

| Scope | Extra fields in `request` | Frame limit |
| --- | --- | --- |
| `params_only` (default) | No history fields | 1 MiB |
| `last_message` | `messages` contains the final message, or `[]` for an empty history | 1 MiB |
| `full_history` | `messages` contains the full conversation and `tools` contains all available tool schemas | 16 MiB |

The host sends `hook/chat.params` with `{ session, root_session?, agent?,
message, scope, request }`. Session, lineage, agent and message IDs are
strings. Each request includes the string `model`, nullable string `system`,
nullable numbers `temperature` and `top_p`, nullable unsigned integer
`max_output_tokens`, nullable string `reasoning_effort`, and `extra`, an
object of string-valued request headers. The scoped arrays contain canonical
`Message` and `ToolSchema` values. `top_p` is carried between hooks in the
same round. The current native provider ABI has no field to send it to a
provider.

The JSON-RPC result is `{ outcome: "continue", patch: { ... } }`. Omitted keys
retain their current values, and `null` clears an optional scalar. A patch
to `extra` replaces the header map. A `last_message` patch may replace its
one visible message or remove it with `messages: []`. Only `full_history`
can replace `tools` or the complete `messages` array. An empty patch keeps
the request unchanged. Hooks fold in load order, and a failed hook leaves
the request available to the next hook. The host also accepts protocol v1
`{ outcome: "continue", request: { ... } }` replies and treats supplied
request fields as replacements, including the legacy `reasoning` and
`headers` names. History replacements still follow the negotiated scope.

Bun handlers return the patch object directly or return `undefined` for no
changes. Bun also accepts the legacy `headers` field and a `request` wrapper.
Each handler gets its own request object and header map. Messages and tools
in scope are read-only. Return replacement arrays to change history or tools.
A throwing handler's edits are discarded. When multiple Bun extensions share
a child, the child registers the widest requested scope and supplies each
extension with its own view.

Native ABI v2 hooks receive the same scoped fields in `input.params` and
default to `params_only`, including the workspace references hook.
An installed bundle can opt into `last_message` or `full_history` by setting
`chat_params_scope` in the JSON or YAML descriptor referenced by its
`resources.hooks` entry with `id: chat.params`. For example, in that descriptor:

```yaml
schema_version: 1
chat_params_scope: last_message
hooks:
  - event: chat.params
    handler: { kind: native, target: adjust-prompt }
```

The scope applies to the bundle's native ABI v2 chat-params hooks. A native
hook may return a sparse patch or edit and return `input.params`. The host
skips decoding any unchanged history fields in the returned object.
