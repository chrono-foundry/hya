# Native ABI v3 tool batches

## Introduction

Native tool batches let a bundle classify a step's candidate calls together and
receive the host's authorized, conflict-free calls in groups. The host schedules
native tools with the same permission, filesystem reservation, and concurrency
rules as its built-in tools. A lossless completion conduit returns terminal
results independently of the submit acknowledgement. Each call has its own
context capability and staged event transaction.

## Usage

Declare `runtime.abi_version: 3`, include `tools` in `runtime.capabilities`,
and list the tools in `resources.tools`. Require host `ToolHost` revision 2
if the tool uses reverse effects. Describe each tool with a handle and
a matching schema name. Set `conduit_completions: true` to serve Tool revision 2.
For example, a bundle exporting `inspect` could use this registration:

```json
{
  "handle": "46",
  "tool": {
    "schema": {"name": "inspect", "description": "Inspect a workspace file"},
    "resultPolicy": "TOOL_RESULT_POLICY_CODING",
    "conduitCompletions": true,
    "bundleParallelism": 16
  }
}
```

For an input such as `{"path":"notes.md"}`, answer `Effects` with a
`READ_ONLY` footprint whose `read_set` includes `notes.md`. When the host
submits the call, use its argument attachment and context token. If resolution
discovers a different target, request a secondary read reservation before
opening it. Publish the JSON result in a host slab on the supplied conduit.
Acknowledge the submit promptly and transfer terminal records with
`hya_v3_conduit_push_batch`. On `TRY_AGAIN`, keep the unconsumed records and
retry when the peer signals `WRITABLE`. The host owns the completion
conduit and closes it after all submitted calls finish.

The mode 18 C fixture runs the protocol inside an engine step:

```sh
CARGO_TARGET_DIR="$PWD/target" cargo test -p hya-backend --lib v3_tool_ -- --nocapture
```

## Interface definitions

The exact wire messages are in
[`bundle.proto`](../../proto/hya/native/v3/bundle.proto),
[`host.proto`](../../proto/hya/native/v3/host.proto), and
[`contract.proto`](../../proto/hya/native/v3/contract.proto).
Use the [conduit ABI](native-v3-conduits.md) for slab ownership and backpressure.

| Interface and method | Request and response |
| --- | --- |
| `bundle.Tool.Effects` (108/3, revision 2) | `EffectsRequest { handle: uint64, workdir: bytes, arguments: AttachmentRef[] }` returns `EffectsResponse { footprints: EffectFootprint[] }` in argument order. Each footprint has `effect_class`, `read_set: string[]`, `write_set: string[]`, and `exclusive: bool`. Paths are resolved relative to the workdir with host symlink and inode checks. Canonical URI targets are exact keys. The query must be side-effect free. |
| `bundle.Tool.SubmitBatch` (108/1) | `SubmitBatchRequest { handle: uint64, calls: ToolBatchItem[], completion_conduit: uint64 }` returns an empty `SubmitBatchResponse` for a conduit submission. Each item includes `operation_id: string`, `context_token: uint64`, `staging_token: uint64`, `deadline_mono_ns: uint64`, `budget_ns: uint64`, the source `call_id` and JSON arguments in `ToolInvocation`, and its actor fence in `ToolCallContext`. Copy any borrowed attachments needed after acknowledgement. A zero conduit handle selects the revision 1 inline result. |
| `bundle.Tool.CancelBatch` (108/4, revision 2) | `CancelBatchRequest { handle: uint64, completion_conduit: uint64, calls: CancelledCall[] }` returns `Empty`. Each entry identifies the source `call_id: string` and the unique `context_token: uint64`. Stop queued and running work and publish one terminal `CANCELLED` per cancelled item still awaiting a terminal result. A result already published wins the race. Cancellation is cooperative and the host waits for terminal records. |
| `host.ToolHost.ApplyEffects` (13/1) | `reserve_targets: ReserveTargets { targets: string[], write: bool }` returns `targets_reserved: ReservedTargets { targets: string[] }` after permission checks and scheduler admission. Use the returned canonical targets. A tool resolving an HTTP redirect must request the destination key before following it. `reserve_files` grants a file token for `post_write` and can extend a revision 2 call's write coverage. Releasing the file token ends its normalization authority. Physical reservations remain held through the result transaction. |

For each conduit completion, publish a record on the host-provided
`BUNDLE_TO_HOST`, `LOSSLESS_ORDERED` conduit with these fields:

| Header field | Value |
| --- | --- |
| `kind` | `TOOL_COMPLETION_RECORD_TERMINAL` (1) |
| `session_id` | 1, the only lane in a per-submission completion conduit |
| `stream_id` | The item's context token |
| `flags` | The terminal C ABI status code |
| `seq` | `NoticesPolicy` on success. Zero inherits the registration policy |
| `conflation_key` | `HYA_V3_MEDIA_JSON` or `HYA_V3_MEDIA_OPAQUE` on success |
| Slab range | One UTF-8 JSON value or opaque bytes on success. An error may include UTF-8 diagnostic text. Opaque output is stored as an artifact, with its URI returned as JSON. |

The host applies the strongest of the registered and completion notices policies.
It uses the usual result limits, after-hooks, and staged event commit rules.
`StageExtensionEvent` uses the item's staging token. A zero staging token
means the current call has no staging authority.

The manifest continues to own the input schema, aliases, protected flag, view,
file operations rule, and overrides, including `hya/bare`. The registration
sets `ends_turn`, the default notices policy, and `ToolResultPolicy`
(`Default`, `SelfBudgeted`, `Coding`, or `CodingWithDiff`). Nonzero
`bundle_parallelism` declarations share a generation-wide cap, using the
smallest declared limit alongside the engine's leaf permits. The engine
acquires generation capacity before the workspace reservation. A tool that
delegates through the host releases its slot while nested work runs.
The host sends
at most 128 items per effects request or submission. Each submission gets
a conduit with a 128-record, 16 MiB lane budget, including record headers
and slab backing allocations. It forwards the
provider's argument bytes when available and unchanged by hooks. Inputs
constructed as host values require encoding, and JSON completion payloads
are decoded once for the existing result pipeline.

`V3Client::tool_batch_metrics()` exposes per-generation counts for effects
requests, acknowledged submits and cancellations, nonempty drains, and
argument encodes.
