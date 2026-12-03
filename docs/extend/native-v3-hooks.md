# Native ABI v3 hooks and stream admission

Native bundles advertise hook interests during `Handshake.Describe`. The
host resolves the bundle generation and applies its matchers before calling
the peer. Use observe conduits for notifications and intercept RPCs when the
host needs a decision before proceeding. The stream governor reserves capacity
in the host separately for root, child, and deeper streams.

## Usage

Declare the native `hooks` capability in `bundle.yaml`. Return a
`HookRegistration` descriptor with a nonzero handle in `DescribeResponse`.
Each interest binds a `hook_point_id` to `OBSERVE` or `INTERCEPT`.

For example, to intercept reads in a turn, register
`hook_point_id = "tool.execute.before"` and `tool_matcher = "read"` in
intercept mode. Return `ToolBeforeOutcome.grant` to assent to other matching
calls to that tool with the same effect for the current turn. An optional
directory narrows the grant to paths within that directory.

To observe completed messages, register `event` in observe mode and set
`event_kinds = ["message_finished"]`. Set `observe_conduit` to the name of a
`ConduitDeclaration` of type `hya.native.v3.stream.HookObservation`. Read
the conduit ID from `NegotiateRequest.conduits`, then drain batches when
`hya_v3_conduit_notify` signals readability.

An official installed bundle can request
`hya.native.v3.host.StreamGovernor` revision 1 in `DescribeResponse.optional`. In its
`Service.Start` handler, call `StreamGovernor.Configure` once. For example,
set the three tier capacities and reservations to `28, 50, 50`, with
`total_capacity = 128`.

An administrator can set the effective limits in `config.toml`. Set step
capacity high enough to reach the stream limits through ordinary turns.

```toml
[admission]
streams = [1000, 200, 100]
steps = [1000, 200, 100]
```

## Interface definitions

### Registration and observe delivery

`HookInterest.hook_point_id` is the canonical string identifier. The
existing `point` enum can identify a built-in point. If both fields are
present, they must agree. Use `<bundle-id>:<point>` for a custom point owned
by the registering bundle. `HookRegistration.permission_identity` optionally
supplies a 32-byte semantic identity for permission decisions. Service health
uses `bundle.Service.Health`.

| Selector | Fields it matches |
| --- | --- |
| `tools` or `tool_matcher` | Tool execution points. Use a name or glob set such as `read\|grep`. The expression also accepts `effect == read_only` and, for after-hooks, `notices == true`. Join predicates with `&&`. |
| `agents` | Agent name globs for visibility, admission, chat parameters, fallback, and permission-mode approval. |
| `event_kinds` | Snake-case event names for `event`, `session.idle`, and `session.error`. |
| `chat_history` and `chat_fields` | History scope and projected fields for `chat.params`. |

Empty matcher selectors admit every value available at their point. A
`HookObservation` record carries the registration handle, canonical point
ID, optional session ID, and a JSON body. The record uses the negotiated
encoding, the conduit data kind, and a generation-local session routing key.
The host accepts `LOSSLESS_ORDERED` and `CONFLATABLE` declarations in the
host-to-bundle direction. Conduits preserve order per session. Conflatable
records replace the previous pending record for each interest in that session
within the byte budget. Observations enter the conduit directly. Its queue
holds up to 256 records per session and 4,096 per conduit. The declaration sets
`session_byte_cap` between 1 KiB and 16 MiB. When the consumer stalls, records
that fit stay ordered and each rejected enqueue increments the sink's drop
counter. The host logs the first drop and subsequent power-of-two totals.
A record that exceeds the negotiated record limit is logged and skipped.
The numeric route ID lasts until the session's pending records drain. Use the
session ID in the observation payload for durable identity.

`event`, `session.idle`, and `session.error` use an event envelope as the
JSON body. Idle uses an assistant message's terminal event and error uses a
session-scoped error event. Session start/end bodies contain `session`.
Other observations use the hook input's JSON fields. A custom observation
carries the caller's JSON body. Event, session start/end/idle/error, and
compaction after are observe points. The remaining dispatch points accept
intercepts.

### Intercepts

`Hook.Intercept` is a unary RPC whose request includes the handle, optional
session ID, built-in point, and typed input. The response's oneof selects the
outcome. Unless a point requires an explicit decision, omitting the outcome
preserves host behavior.

| Point | Input and result |
| --- | --- |
| `permission.ask`, `permission.approve`, `tool.visibility` | Permission action/resource or tool candidates. Responses may mark identical decisions as `CALL`, `TURN`, or `SESSION` scoped. A turn cache expires when the live turn lease changes. The host may evict decisions when its cache fills. |
| `tool.execute.before` | Tool invocation and message ID. The reply may rewrite arguments, veto, or grant within the current turn. |
| `tool.execute.after` | Tool invocation, result, notices flag, and a per-invocation staging token when called inside a result transaction. Use that token in `SessionStore.StageExtensionEvent` to stage an owned extension event. An optional registered `CommitObserver` receipt runs after the result transaction commits. |
| `chat.params` | JSON parameter attachment with a `PARAMS_ONLY`, `LAST_MESSAGE`, or `FULL_HISTORY` view. Supported field mask paths are `model`, `system`, `temperature`, `top_p`, `max_output_tokens`, `reasoning_effort`, `extra`, `messages` and `tools`. Return a JSON object containing only fields being changed. |
| `turn.admit` | Session lineage and optional actor fence. Return admit, refuse with reason, steer, or a nonzero readiness handle. The host waits on one cancellable `Hook.AwaitReadiness` call. The peer completes it when the turn can proceed and owns the lifetime of the readiness handle. |
| `command.execute.before` | Command, arguments and text. Return rewritten text or `ExecuteUserTool` for an authenticated inbound shell command. |
| `message.user.before`, `experimental.text.complete` | User text or completed assistant text and its part/message identifiers. Return replacement text. |
| `model.fallback`, `compaction.before` | Failed model attempt and prior routes, or compaction trigger and token estimate. Return a replacement model, replacement compaction instructions, or a compaction skip. |
| `turn.stop`, `run.headless`, `session.restore` | Finish cause, headless phase with optional finish reason, or session restore. Results report held work, a pending-work line, or restore text respectively. Dropping a pending headless call sends advisory cancellation to the peer. |
| `session.close.before`, `runtime.restored` | Lifecycle barriers. RPC failure refuses the close or fails restoration. |

Custom intercepts use `Hook.InvokeDeclared` with the same registration
handle, the namespaced point name, and JSON input/output attachments.

### Stream governor

`host.StreamGovernor.Configure(ConfigureRequest) -> Empty` accepts exactly
three `StreamTier` records for depths `0..=0`, `1..=1`, and `2+`.
The last tier omits `max_depth`. Each positive `capacity` equals its
`reserved` count. `total_capacity` equals their sum. A second
configuration request returns `ALREADY_EXISTS`. An explicit
`[admission].streams` setting supplies the effective capacities and selects
host-owned admission even when an older bundle exports a stream-permit hook.

`model.stream.permit` is a legacy native ABI v2 hook resource. Its wire ID
remains reserved in ABI v3. A configured host acquires and releases its permits in the
stream path with zero FFI calls for stream admission.
