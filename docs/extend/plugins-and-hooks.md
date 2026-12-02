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

One JSON object per line on `stdin`/`stdout` (max 1 MiB per frame; write debug logs only to `stderr`!):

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

Each inbound NDJSON line may contain up to 16 MiB before its LF delimiter
(including any preceding CR). An oversized line or stdout pipe failure
terminates the adapter transport. Replies use the original JSON-RPC
request IDs, and independent calls can reply out of admission order.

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
| `tool.execute.before` | **Guard (fail-closed!)** | Inspect `{ session, tool, input }`; return `{ outcome: "continue", input }` to rewrite args, or `{ outcome: "veto", reason }` to block execution. **If your plugin crashes or times out here, Hya blocks the tool call automatically for safety.** |
| `tool.execute.after` | Enrichment (fail-open) | Inspect or transform `{ status: "ok" \| "err", output }` before the model sees it. |
| `permission.ask` | Permission chain | Auto-answer prompts (`allow_once`, `allow_always`, `reject`, or `defer` to pass to the next handler / user). |
| `permission.approve` | Mode approver | Answers prompts when the user selects your bundle's custom `permission_modes:` mode. |
| `chat.params` | Enrichment (fail-open) | Rewrite `request` (`model`, `system`, `temperature`, `reasoning`, extra HTTP `headers`) before a provider round starts. |
| `model.fallback` | Failover | Pick `{ outcome: "retry", model: "provider/model" }` or `{ outcome: "give_up" }` when a model fails before streaming. |
| `message.user.before` / `command.execute.before` | Enrichment (fail-open) | Rewrite incoming user prompt or slash-command text before admission. Only a native hook can claim and run a command: `hya/direct-shell` claims a `!` shell turn (`command: "!"`, `text` is the command line), and only native hooks registered before it can rewrite that line. While a native hook claims `!`, JSON-RPC plugins do not see it. |
| `compaction.before` / `compaction.after` | Observation | Notified in a balanced 1:1 pair before and after automatic 80% context window reductions (whether resolved by an extension or by kernel rewrite) and manual `/summarize` reductions. |
| `<bundle-id>:<point>` (for example `hya/goal:evaluate`, `hya/loop:verifier`, `hya/loop:planner`, `hya/loop:should_stop`, `hya/multi-agent:spawn`) | Bundle-declared point | Answer a hook point another bundle declares; the declaring bundle defines the JSON payloads. The first plugin that returns a non-`null` reply wins; a failing plugin is skipped, and an observer that replies `null` lets the next one run. |
| `session.start`, `session.end`, `event` | Observation | Observe session lifecycle or receive best-effort event envelopes. |
