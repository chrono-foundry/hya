# `hya.v2` Protocol Overview

Every client—Hya's own TUI (`packages/hya-tui`), the browser WebUI, code editors via [`hya acp`](../guide/editor-integration.md), headless CLI commands routed through the daemon, and your own custom scripts or apps—talks to the Hya server over one clean-sheet unified contract: **`hya.v2`** (15 services, 100 RPCs, defined in `proto/hya/v2/`).

Both protocols are served **on the exact same port** (`hya server run --bind 127.0.0.1:8080`):
- **HTTP/JSON + Server-Sent Events (SSE) + WebSocket** under `/v2/*` (see **[OpenAPI Schema](openapi.json)** and **[Generated API Reference](api-reference.md)**).
- **gRPC** (`hya.v2.*` over HTTP/2 `h2c`)—any request with `content-type: application/grpc*` routes automatically to `V2Grpc` on the same port and shares the exact same live server state.

---

## 1. Base rules: Host guard, scoping & JSON wire format

### Allowed `Host` names (DNS-rebinding protection)

Every HTTP request (and gRPC `:authority`) must name `localhost`, `127.0.0.1`, `[::1]`, a non-wildcard `--bind` IP, or a hostname explicitly passed via `--allow-host <name>`. Any other `Host` header is rejected immediately with `403 permission_denied`.

### Directory scoping (`directory`)

The Hya server has **no working directory of its own**. Clients pass an absolute `directory` path on the backend machine whenever calling workspace-scoped routes:
- On `GET` / `DELETE`: query parameter `?directory=/abs/path`
- On `POST` / `PUT` / `PATCH`: JSON body field `"directory": "/abs/path"`
- On session-bound calls (`CreateTurn`, `ForkSession`, `InvokeSessionBundleApi`, etc.): Hya uses the session's own recorded `workdir` and Project roots automatically.

*(Note: The removed `x-hya-directory` HTTP header returns `400 invalid_argument` if sent.)*

### Canonical ProtoJSON rules

All `/v2` JSON bodies follow standard Protobuf JSON (`protojson`):
- Field names are `lowerCamelCase`; unset/default fields are omitted.
- Enums serialize as full string names (e.g. `"TURN_STATE_RUNNING"`, `"SESSION_KIND_PROJECT"`).
- **64-bit integers (`int64`, `uint64`) serialize as strings** (e.g. `"seq": "42"`, `"input": "1250"`).
- Timestamps use RFC 3339 (`"2026-11-28T14:00:00Z"`), and `bytes` use standard base64.

---

## 2. Driving a conversation in 4 HTTP calls

### Step 1: Ensure a Project & create a Session

```sh
# 1. Find or create a Project for a folder
curl -sS -X POST http://127.0.0.1:8080/v2/projects/ensure \
  -H 'content-type: application/json' \
  -d '{"path": "/home/me/my-app"}'

# 2. Create a Session in that Project (or pass {"kind": "SESSION_KIND_TEMPORARY"} for scratch)
curl -sS -X POST http://127.0.0.1:8080/v2/sessions \
  -H 'content-type: application/json' \
  -d '{"agent": "hya-main", "model": "anthropic/claude-sonnet-4-6", "workdir": "/home/me/my-app"}'
```

*(Clients building a full UI can also call `GET /v2/bootstrap?directory=/home/me/my-app` to load providers, models, agents, skills, commands, and pending prompts in a single round trip.)*

### Step 2: Subscribe to the live SSE event stream

Open `GET /v2/sessions/{session}/events/stream` **before** submitting a turn so you don't miss early streaming deltas:

```sh
curl -N http://127.0.0.1:8080/v2/sessions/hysec_.../events/stream
```

Each SSE `data:` line is a JSON `StreamFrame`:
- **`seq == "0"` (live-only deltas):** Fast streaming text/reasoning chunks, `busy` transitions, `catalogUpdated`, `projectsUpdated`, or `serverStopping`. Not replayed from disk.
- **`seq > "0"` (durable events):** Committed messages, tool calls/results, usage records (`tokensRecorded`), todo updates, `extensionEvent` frames, and `messageFinished`.
- **`resync`:** Emitted if a slow consumer lagged behind the in-memory ring buffer—catch up via `GET /v2/sessions/{session}/events?sinceSeq=<last_seq>` or re-read `GET /v2/sessions/{session}/messages`.

The server sends committed events and transient deltas through one ordered
client feed. ABI v2 host observers receive durable events and transient
non-delta notifications through a separate broadcast. After a missed
notification, the Project and session-list busy trackers reconcile against
current engine turns, native service work, and server runs. This includes
sessions whose creation the store has acknowledged in memory while SQLite
is stalled. Project reads also consider those sessions when reporting
`busy`. The trackers retry failed metadata reads and incomplete active-session
snapshots during their next sweep.

Rust server embeddings can sample `AppState::gap_fill_requests() -> u64`. It
counts `resync` frames emitted to SSE and gRPC clients due to lag, starting at
zero for each initialized server state. For example, one stalled client
receiving a `resync` with no other lagged clients advances the count by one.

Rapid provider deltas are batched to reduce live frame traffic. A quiet model
stream publishes its first delta immediately. Under sustained load, timed
flushes send at most one concatenated fragment across the stream every 17 ms.
Buffered parts take turns in the order their pending fragments arrived.
Ending a text or reasoning part flushes its own pending fragment immediately,
before replacement. Pending text and reasoning fragments also flush before
durable starts and when the stream exits. A tool call's pending input fragment
is dropped at its tool request and at those points instead: the request's
`toolStateChanged` carries the complete `inputJson`, so a burst of tool calls
stays within the 17 ms pacing. A stream interrupted before a call's request
emits no `toolStateChanged` with `inputJson` for that call, and its live input
may end at an earlier fragment.

Subscribe with `StreamSessionEvents` over SSE or gRPC and append each live
`PartAppended.text_delta` string to the part identified by `PartAppended.part`.
For example, `"Hel"` followed by `"lo"` and a single `"Hello"` produce the same
text. Tool-call fragments carry raw argument JSON, and `ToolStateChanged`
supplies the complete tool input.

Rust SDK clients can seed a `SessionMirror` with
`SessionMirror::from_messages(Vec<MessageInfo>, last_seq: u64)` and call
`mirror.apply(&frame)` for each `StreamFrame`. A `true` return signals the need
to reconcile with the projection. The mirror indexes each message's parts by
ID, and `mirror.message(id)` returns the parts in display order. A
`PartDeleted` removes the named part and keeps the remaining parts in order.

### Step 3: Start a Turn (`prompt`, `command`, or `shell`)

```sh
curl -sS -X POST http://127.0.0.1:8080/v2/sessions/hysec_.../turns \
  -H 'content-type: application/json' \
  -d '{"prompt": {"text": "Run the unit tests and summarize any failures"}}'
```

`CreateTurn` returns immediately while the turn streams on SSE until `messageFinished` (`FINISH_REASON_STOP`, `FINISH_REASON_CANCELLED`, etc.). If a turn is already running on that session, a second `CreateTurn` returns `409 session_busy`—queue follow-up user messages client-side. For `prompt` and `command` turns, when the server's step capacity and admission queue for that session's depth are full, `CreateTurn` returns `429 overloaded` (gRPC `RESOURCE_EXHAUSTED`) and admits nothing. A `shell` turn takes no slot before admission; it waits for its step after admission. A turn that waits in the queue past the admission timeout still ends with error code `overloaded`.

Synchronous clients can wait for a turn's final result with the session and turn IDs from `CreateTurn`.

```sh
curl -sS -X POST "http://127.0.0.1:8080/v2/sessions/$session/turns/$turn/wait?timeoutMs=60000"
```

The equivalent RPC is `hya.v2.Turn.WaitTurn(WaitTurnRequest) -> TurnInfo`. The request takes the string fields `session` and `turn` and the unsigned 64-bit field `timeout_ms` (`timeoutMs` in the HTTP query). Zero waits indefinitely. Nonzero values are capped at 600,000 ms. The response includes `id`, `session`, `state`, `finish`, `errorCode`, and `errorMessage` (protojson omits default values). If the deadline elapses first, a live turn returns `TURN_STATE_RUNNING` and keeps executing. A client can cancel it separately with `POST /v2/sessions/{id}/turns/{turn}/cancel`.

Live waiters share a completion notification after the admitted run releases its server slot and host-tracked continuation work settles. The host tracks active engine leases and work reported through `NativeService::is_session_busy`. A service that schedules a follow-up out of band after the session becomes idle, without reporting pending work through this interface, starts a separate turn. A historical wait returns the last settled assistant outcome recorded after the requested prompt and before the next user prompt. If the session is deleted while a client waits, the call returns `session_not_found`.

### Step 4: Answer permission & question prompts (`Interactions`)

When a tool needs user approval (or calls `ask_user`), a `permissionRequested` or `questionRequested` frame arrives on the stream (and appears in `GET /v2/interactions`). Answer it to unblock the turn:

```sh
curl -sS -X POST http://127.0.0.1:8080/v2/interactions/perm_.../respond \
  -H 'content-type: application/json' \
  -d '{"permission": {"allowed": true, "persist": false}}'
```

Set `"persist": true` for *Always allow* (saved in `/v2/permissions/rules`).

#### Grouped permission approvals

A model step can park many calls against the same normalized permission
pattern. The server publishes one prompt per group so clients can inspect
and answer the shared decision. A permission interaction with a `group`
advertises an opaque `groupKey`, verbatim `groupPattern`, `effectClass`,
`memberCount`, up to three `sampleMembers`, and `availableScopes`.
The effect classes are `read_only`, `workspace_write`, `process_exec`,
`network_external`, `session_control`, and `irreversible`. The legacy
`payload` still describes the first waiting member.
Calls of different effect classes get separate groups, including calls
that ask to access the same external directory. Temporary grants match the
group's effect class as well as its capability.

List members in request order using `page.limit` (default 50, maximum 500)
and `page.cursor` (the preceding response's `page.nextCursor`). For example,
after reading the prompt ID into `request`, inspect the group and let at most
five executions use a session grant.

```sh
base=http://127.0.0.1:8080
curl -sS "$base/v2/interactions/$request/members?page.limit=25"
curl -sS -X POST "$base/v2/interactions/$request/respond" \
  -H 'content-type: application/json' \
  -d '{"permissionGroup":{"decision":"PERMISSION_GROUP_DECISION_ALLOW","scope":"APPROVAL_SCOPE_SESSION","budget":5}}'
curl -sS "$base/v2/permissions/grants?session=$session"
curl -sS -X DELETE "$base/v2/permissions/grants/$grant?session=$session"
```

| `hya.v2.Interactions` RPC | Request and response |
| --- | --- |
| `ListInteractionMembers` | `request: string`, `page: PageRequest` → `members: PermissionGroupMember[]`, `page: PageInfo`. Members have `id`, `messageId`, `callId`, `action`, `resource`, `tool` (strings) and `input` (optional protobuf `Struct`). |
| `RespondInteraction` | `request: string`, `permissionGroup: PermissionGroupResponse` (oneof) → `applied: bool`. The group response contains `decision: PermissionGroupDecision`, `scope: ApprovalScope`, `budget: optional uint32`. |
| `ListSessionGrants` | `session: string`, `page: PageRequest` → `grants: SessionGrant[]`, `page: PageInfo`. A grant has `id`, `session`, `toolOrEffect`, `pattern` (strings) and `remainingBudget: optional uint32`. |
| `RevokeSessionGrant` | `session: string`, `grant: string` → `revoked: bool`. An absent grant returns false. |

`ALLOW` requires one advertised scope. `CALL` answers only the first member
and accepts an omitted budget or 1. `STEP`, `TURN`, and `SESSION` authorize
matching calls for the named lifetime. Their optional positive budget is
charged at execution start. Remaining calls can prompt again after the
budget is exhausted. Each repark gets a new prompt without adding members
to a prompt the client has already seen. `ALWAYS` uses the saved-rule path
and takes no budget. Read-only external-directory prompts omit `ALWAYS`
because saved directory rules also apply to writes.
Use `PERMISSION_GROUP_DECISION_DENY_GROUP` to reject all waiting members
or `PERMISSION_GROUP_DECISION_SPLIT_INDIVIDUAL` to replace the group with
individual prompts. Both decisions omit scope and budget. The generated
[API reference](api-reference.md) defines the full schemas and enum values.

A legacy reply with `persist: false` still answers only the first member.
The stream sends `interactionResolved` for the answered ID and a new
`permissionRequested` with a fresh interaction ID if members remain.
Clients should page the group again using the new ID. In Rust, use
`Sdk::respond_permission_group(&interaction, response)`, which checks for
the typed group before sending a grouped reply.

Session grants are process-local and belong to the issuing session.
`StreamEvent.sessionGrantChanged` carries `grant: SessionGrant` and
`change: SessionGrantChange` (enum values `SESSION_GRANT_CHANGE_CREATED`,
`SESSION_GRANT_CHANGE_REVOKED`, and `SESSION_GRANT_CHANGE_EXHAUSTED`). It
has sequence zero and is delivered on live SSE and gRPC streams, including
the interaction-only global stream.
After reconnecting or receiving a resync, call `ListSessionGrants` for the
current state.

---

## 3. Domain Extensions: `BundleApi` & `ExtensionEvent`

In `hya.v2`, core services contain zero domain-coupled RPCs (workflows, subagent steering/archiving, channel inspection). Instead, both **Native ABI v2** (`NativeBundleApiHandler`) and **JS process** bundles expose domain routes uniformly through **`hya.v2.BundleApi`**, and domain state flows through **`Event::Extension` → `ExtensionEvent` → `SessionInfo.extensions`**:

| RPC / Route | Purpose |
| --- | --- |
| `GET /v2/bundle-apis` (`BundleApi.ListBundleApis`) | Discover every bundle endpoint visible in the requested `session`, `directory`, or global scope. |
| `ANY /v2/sessions/{session}/bundles/{bundle}/{path}` (`BundleApi.InvokeSessionBundleApi`) | Invoke a session-scoped bundle endpoint (`{bundle}` is percent-encoded, e.g. `hya%2Fworkflow` or `hya%2Fmulti-agent`). Returns the handler's HTTP status and JSON body verbatim. |
| `ANY /v2/bundles/{bundle}/api/{path}` (`BundleApi.InvokeGlobalBundleApi`) | Invoke a global (non-session) bundle endpoint (e.g. `GET /v2/bundles/hya%2Fworkflow/api/workflows?directory=/abs/path`). |

### First-party `BundleApi` routes

- **`hya/multi-agent`:** `GET .../members`, `POST .../archive`, `POST .../steer`
- **`hya/workflow`:** `GET /v2/bundles/hya%2Fworkflow/api/workflows?directory=<abs>`, `GET /v2/sessions/{id}/bundles/hya%2Fworkflow/state`, `POST /v2/sessions/{id}/bundles/hya%2Fworkflow/command`
- **`hya/agent-channels`:** `GET /v2/sessions/{id}/bundles/hya%2Fagent-channels/{channels,channels/{channel}/messages,inbox,team-status}`
- **`hya/coding-extras`:** `GET /v2/bundles/hya%2Fcoding-extras/api/lsp/symbols?directory=<abs>&query=<name>&limit=<n>` searches workspace symbols through the language servers configured in the bundle’s TOML settings (`lsp`). `directory` must be an absolute path to an existing directory inside a registered Project root or active session workspace (`ProjectScope` containment; outside paths or symlinks escaping the workspace answer `403 permission_denied`; non-directories answer `400 invalid_argument`), and is gated by the host's `Action::custom("lsp")` permission policy (`403 permission_denied` when denied). `limit` defaults to 10 and is capped at 100. Cached LSP client processes are bounded by an LRU eviction cap (default 32) with clean shutdown of evicted servers. The reply is `{"symbols": [{"path", "name", "kind", "lineNumber"}]}`: `path` relative to `directory`, `kind` one of `SYMBOL_KIND_FUNCTION`, `SYMBOL_KIND_TYPE`, `SYMBOL_KIND_MODULE`, `SYMBOL_KIND_OTHER`, `lineNumber` 1-based. No configured server answers an empty list; a server failure answers `502` with `error.code` `lsp_failed`; with the bundle disabled the route is `404` `bundle_api_not_found`. This replaces the removed `Files.SearchSymbols` (`GET /v2/fs/symbols`).

#### Workspace files and worktrees

The native `hya/workspace-files` bundle provides filesystem browsing for
frontends, Git worktree management, and configured project reference hooks
(`HookPoint::ChatParams` `<available_references>` XML prompt injection and
`HookPoint::PermissionAsk` `ExternalDirectory` auto-approval for configured
`references:` entries). The full profile enables it by default.
`hya --bare` and a full profile with
`bundles.builtin.disable: [hya/workspace-files]` omit its endpoints and hooks.
The TUI uses these routes for `@file` suggestions, Project root completion, and
remote image reads. These calls replace the former `Files` and `Worktrees`
RPCs and their direct `/v2/fs/*` and `/v2/worktrees*` HTTP routes.

For HTTP, prefix the paths below with
`/v2/bundles/hya%2Fworkspace-files/api`. For gRPC, call
`BundleApi.InvokeGlobalBundleApi` with `bundle: "hya/workspace-files"`,
the indicated method and path, and the same query or body; gRPC calls enforce
the same host allowlist, relay browser refusal, and `x-hya-directory` header
guard as HTTP. Every call requires an absolute `directory` string contained
within a registered Project root or active session workspace (`ProjectScope`;
outside paths or escaping symlinks answer `403 permission_denied`). GET takes
`directory` in the query; worktree write endpoints (`POST /worktrees`,
`POST /worktrees/{worktree}/reset`, `DELETE /worktrees/{worktree}`) accept
`directory` in the JSON body or query string.

```sh
curl --get http://127.0.0.1:8080/v2/bundles/hya%2Fworkspace-files/api/fs/find \
  --data-urlencode "directory=$PWD" --data-urlencode 'pattern=**/*.rs' \
  --data-urlencode 'limit=20'
```

| Method and path | Additional input | JSON success body |
| --- | --- | --- |
| `GET /fs/read` | `path` string, `maxBytes` uint64 (`0` or omitted caps at 10 MiB; hard ceiling 25 MiB) | `{content, text, mime}`. Standard base64, a UTF-8 boolean, and a MIME string. |
| `GET /fs/list` | Optional `path` string (empty lists the root) | `{entries: [{name, kind, size, timeModified}]}`, sorted by name. `kind` is `DIR_ENTRY_KIND_FILE`, `DIR_ENTRY_KIND_DIRECTORY`, or `DIR_ENTRY_KIND_SYMLINK`. `size` is a decimal byte count string and `timeModified` is RFC 3339. |
| `GET /fs/find` | `pattern` glob string, optional `limit` uint32 (500 default, 2,000 cap); symlink-safe blocking walk | `{paths: string[]}`. Sorted relative paths. |
| `GET /fs/search` | `query` literal string, optional `glob` string and `limit` uint32 (200 default, 1,000 cap); symlink-safe blocking walk skipping files > 2 MiB | `{matches: [{path, lineNumber, text}]}`. Relative path, 1-based line number, and up to 400 characters of the matching line. |
| `GET /worktrees` | — | `{worktrees: Worktree[]}`. Lists linked worktrees other than the source directory. |
| `POST /worktrees` | Optional `name` string | `Worktree`. Creates a worktree from the source HEAD with a `compat/<slug>` branch. |
| `POST /worktrees/{worktree}/reset` | — | `Worktree` with `id`, `path`, `branch`, and `head`. Resets to the source HEAD and removes untracked and ignored files. |
| `DELETE /worktrees/{worktree}` | — | `{}`. Removes a linked worktree and its branch (refuses the primary workspace with `400 invalid_argument`). Deleting a missing worktree succeeds. |

`Worktree` has string `id`, `path`, `branch`, and `head` fields. Percent-encode
the whole absolute path as one `{worktree}` segment. Read and list accept
relative paths and absolute paths within `directory`. Argument errors answer
`400 invalid_argument`, workspace-boundary violations answer `403 permission_denied`,
and missing worktrees on reset answer `404 not_found` with an
`{error: {code, message}}` body.

### `ExtensionEvent` wire shape (`proto/hya/v2/events.proto`)

Every durable `Event::Extension` emitted by a bundle streams inside `StreamEvent.extension_event` (protojson `extensionEvent`):

```json
{
  "seq": "19",
  "session": "hysec_...",
  "timeRecorded": "2026-11-28T14:00:00Z",
  "extensionEvent": {
    "sessionId": "hysec_...",
    "bundle": "hya/workflow",
    "kind": "workflow_stage_started",
    "payload": { "stage": "plan", "member": "main/hya-pir-planner-1" }
  }
}
```

Folded per-bundle state produced by each bundle's `ProjectionReducer` is returned on `SessionInfo.extensions` (a `google.protobuf.Struct` keyed by bundle ID, e.g. `session.extensions["hya/workflow"]`).

---

## 4. Session lifecycle features

- **Archived sessions:** `PATCH /v2/sessions/{id}` with `{"archived": true}` hides a finished root session from default `GET /v2/sessions` listings without deleting it (`?includeArchived=true` includes them; sending a new turn unarchives automatically).
- **Ephemeral sessions:** Passing `"ephemeral": true` on `POST /v2/sessions` marks a pre-opened empty session so the server automatically deletes it ~5 seconds after the last client stream disconnects if zero messages were ever sent.
- **Temp chats:** Passing `"tempChat": true` (with a `workdir`) on `POST /v2/sessions` creates a session for throwaway work, such as an orchestrator's title generation, that leaves nothing behind. The server deletes it, used or not, ~5 seconds after the last client stream on it disconnects (cancelling a turn it still runs, its subagent sessions with it), and it never registers a Project: it joins the Project that already contains `workdir`, else it has none (`SESSION_KIND_TEMPORARY`, working in `workdir`). `SessionInfo.tempChat` reports it; a fork of a temp chat is an ordinary session. The mark is the session metadata key `tempChat`, so it survives a daemon restart, whose startup sweep drops abandoned temp chats.
- **Undo, Redo & Fork:** `POST /v2/sessions/{id}/revert` (`{}` to undo, `{"undo": true}` to redo) rolls back both transcript messages and modified files on disk; `POST /v2/sessions/{id}/fork` clones the session history up to the head or before a chosen `messageId`.
- **PTY WebSockets:** `POST /v2/pty` spawns a server terminal and `/v2/pty/{id}/ws` streams `PtyClientFrame` / `PtyServerFrame` JSON frames over WebSocket (or `StreamPty` over bidirectional gRPC).
- **Session-scoped MCP overlays (`OpenMcpSession`):** Local adapters such as [`hya acp`](../guide/editor-integration.md) call `POST /v2/mcp/session` (SSE) with `{workdir, model?, session?, ephemeral?, tempChat?, peers: [{name, socket} | {name, url, transport?, headers?}]}` to attach MCP servers to a new session (or to the existing `session`) for the lifetime of the stream. A `socket` peer is a client-hosted stdio server bridged over a private Unix socket; a `url` peer is a remote Streamable HTTP (`transport: "http"`, the default) or HTTP+SSE (`"sse"`) server the backend connects to itself, sending `headers` with every request. A later stream on the same session replaces its peers; `ephemeral` and `tempChat` create the new session ephemeral or as a temp chat.
- **Failed-turn error codes:** When a turn finishes in `TURN_STATE_FAILED`, both `MessageInfo.error` and `TurnInfo.errorCode`/`errorMessage` report one of `provider_auth` (expired OAuth login or HTTP `401`/`403`), `provider_error`, `tool_error`, `store_error`, `bundle_error`, `runtime_refresh_error`, `agent_definition_missing`, `invalid`, or `turn_already_active`.
- **Server shutdown:** When the daemon stops or restarts (`hya server stop|restart`), every open SSE and gRPC stream receives a final `serverStopping { reason: "stop" | "restart" | "signal" }` frame and closes cleanly.

---

## 5. Pagination & Error Codes

Paginated endpoints accept `?page.limit=50&page.cursor=<opaque>` and return `page: { nextCursor, hasMore }`.

Errors always return a consistent JSON envelope (`{ "error": { "code": "...", "message": "..." } }`) mapped 1:1 to HTTP and gRPC status codes. Because multiple wire error codes can map to the same gRPC status code (for example, both `session_busy` and `failed_precondition` map to gRPC `FailedPrecondition`), every `hya.v2` gRPC error response—including forwarded `BundleApi` errors—also attaches the stable wire code in the `x-hya-error-code` ASCII trailing metadata header. Clients (such as `packages/hya-tui`'s `--grpc` transport) MUST inspect `x-hya-error-code` rather than matching message text or conflating all `FailedPrecondition` responses with `session_busy`.

| Error `code` (`x-hya-error-code`) | HTTP | gRPC | When it happens |
| --- | --- | --- | --- |
| `invalid_argument` | `400` | `InvalidArgument` | Bad JSON, missing `directory` scope, relative path, or invalid cursor. |
| `permission_denied` | `403` | `PermissionDenied` | Disallowed `Host` header, browser request over relay, or loopback-only `RelayControl` RPC called remotely. |
| `not_found` / `session_not_found` | `404` | `NotFound` | Unknown resource or deleted session ID. |
| `session_busy` | `409` | `FailedPrecondition` | Turn or Workflow already running on that session (gRPC clients check `x-hya-error-code: session_busy` to retry/retain queued prompts). |
| `failed_precondition` / `conflict` | `409` | `FailedPrecondition` | Resource busy (e.g. deleting a Project with active sessions) or stale revision (distinct from `session_busy` via `x-hya-error-code`). |
| `bundle_api_bad_request` / `not_found` / `method_not_allowed` / `failed` | `400`/`404`/`405`/`502` | `InvalidArgument`/`NotFound`/`Unimplemented`/`Unavailable` | Custom Bundle HTTP API (`BundleApi`) routing or handler errors. |
| `overloaded` | `429` | `ResourceExhausted` | Admission capacity and its queue are full. For `prompt` and `command` turns, `CreateTurn` reserves the session depth's step slot (or a queue slot) before admitting the prompt, so an excess turn is refused here and nothing is admitted; retry later. |
| `unavailable` | `503` | `Unavailable` | Server shutting down, remote relay offline, or unconfigured capability. |
| `internal` | `500` | `Internal` | Unexpected server failure. |

For every service, route, and schema field, see **[SDK & Client Integration](sdk.md)** and the **[Generated API Reference](api-reference.md)**.
