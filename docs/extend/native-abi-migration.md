# Native ABI v2 → v3 migration guide

## Introduction

Port a v2 native bundle by keeping its domain logic, schemas and durable
event formats, then replacing its registration, host access and live
execution adapters. The v3 boundary uses scoped in-process RPC for control
and batched conduits for observations and completions. Native ABI v3 is the supported runtime. This guide covers bundle code and publication, plus the one-time host cutover. For host settings, see the separate guide to
[migrating Config v2 to v3](../guide/migration-v2-to-v3.md).

## Usage

### Upgrade an installed host and its bundles

From Hya 0.55.x, use the installer for the first release that requires ABI
v3. Older `hya update` builds may expect the lockstep identity fields and
parse replacement packages with the legacy loader. Use your existing
installation prefix and preserve the installed registry.

```sh
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --bare --prefix "$HOME/.local"
hya bundle list --scope user
hya bundle upgrade --all -y
```

`--bare` skips profile installation so the upgrade command can replace
existing records in place, including at equal SemVer. Point `--registry`
to your mirror if needed. Use `hya bundle remove ID -y` for a retired
bundle you no longer use. For a locally authored bundle, rebuild and
package it with the v3 SDK before reinstalling it.

### Registration and tool execution

Replace the four-crate lockstep SDK and `export_native_bundle_v2!` with
`hya-bundle-sdk`, a `BundleAuthor` implementation and
`export_native_bundle_v3!`. Declare `runtime.abi_version: 3` in your
Schema v2 manifest. Match the library's ID, version, required and optional
interface revisions, and encoding to that manifest. Register a tool through
`DescribeResponse.registrations` and keep its JSON descriptor under
`resources.tools`. For a revision 2 tool, use `Tools<T>` to dispatch batches,
apply per-item context and send terminal results on a lossless conduit.

A v2 `task` tool would call a method on the host trait object:

```rust,ignore
let exists = runtime.session_store().session_exists(session).await?;
```

The v3 equivalent declares SessionStore (ID 1, minimum revision 1) and calls
the generated method from the invocation context:

```rust,ignore
use hya_bundle_sdk::{Packet, dispatch::host::session_store, wire::SessionRef};

let exists = context.host()
    .call(session_store::SESSION_EXISTS, Packet::new(SessionRef {
        session: session.to_string(),
    }))
    .await?
    .message.exists;
```

Replace v2 `ToolCtx` and `ExtensionPlanes` lookups with
`ToolBatchItem.context` for typed session, lineage and roster data and
`ToolHost.ApplyEffects` for operations such as permission checks. The host
still enforces the invocation scope. A CLI driver moves from
`NativeDriver::run` to `bundle.Driver.Run`. Register BundleApi endpoints
using `ApiRegistration` and implement `bundle.BundleApi.Handle`. The
`cli` entries and public Hya API routes can stay the same.

### Fold state into immutable reducer generations

A v2 `ProjectionReducer` updated host-owned JSON for each envelope, for
example `projection.extensions.insert(bundle_id, json!(count))`.
In v3 the bundle owns its state. In `Reducer::apply`, fold an ordered
batch over an `Arc<State>` and return new state only if it changed.
For a counter over matching events:

```rust,ignore
// base: Arc<Counter>, events: &[hya_bundle_sdk::Envelope]
let added = events.iter().filter(|envelope| is_counted(envelope)).count();
Ok(hya_bundle_sdk::reducer::Fold {
    state: (added != 0).then(|| Counter { count: base.count + added }),
    tool_output_overrides: Vec::new(),
})
```

Use copy-on-write for larger state and share unchanged fields with the base.
`Reducers<R>` gives the host a `StateHandle` for each changed generation.
Report its retained bytes and materialize JSON in `read` for a masked view
or checkpoint. An unchanged fold preserves the lease and advances the
watermark. Keep old generations readable until the host releases them.
See [projection reducers](native-v3-reducers.md) for restore and replay.

### Declare observe and intercept interests

A v2 `NativeHook` filtered generic event callbacks itself and returned
decisions from dedicated callbacks such as `tool_before`. In v3, declare
the filters up front. For example, these two protojson `HookInterest`
objects select message completion notifications and a synchronous decision
for shell-tool calls:

```json
[
  {
    "hookPointId": "event",
    "mode": "HOOK_MODE_OBSERVE",
    "eventKinds": ["message_finished"],
    "observeConduit": "finished-messages"
  },
  {
    "hookPointId": "tool.execute.before",
    "mode": "HOOK_MODE_INTERCEPT",
    "toolMatcher": "bash"
  }
]
```

Add a host-to-bundle `ConduitDeclaration` named `finished-messages` with
message type `hya.native.v3.stream.HookObservation`. Bind the grant in
`Negotiate` and drain batches on readability. Implement
`Hook.Intercept` for the second interest. Its typed `tool_before` result
can replace arguments, veto the call or grant matching calls for the turn.
See [hooks and stream admission](native-v3-hooks.md) for supported selectors
and point-specific outcomes.

### Move stream permits into the host

Remove the v2 `model.stream.permit` hook and its `NativeStreamPermit`
guard. Configure the three depth tiers in the host. For example, to reserve
28 streams for roots, 50 for direct children and 50 for deeper sessions:

```toml
[admission]
streams = [28, 50, 50]
```

An official installed bundle can also request
`hya.native.v3.host.StreamGovernor` revision 1 and configure the policy once
from `Service.Start`. Send `total_capacity: 128` and tiers with
`(min_depth, max_depth, capacity, reserved)` of `(0, 0, 28, 28)`,
`(1, 1, 50, 50)` and `(2, absent, 50, 50)`. Explicit administrator
settings take precedence. The host accounts for depth and releases permits
after a retry, completion or cancellation.

### Own the executor and make lifetimes explicit

Replace v2 runtime borrowing via `hya_native_with_runtime_v2` and the
`hya_native_share_deadline_v2` shared cell with the SDK's private per-generation
executor. Read `context.deadline_mono_ns()` and `context.budget_ns()` from
each call. Both are nanoseconds, and zero means unset. Compare the deadline
against the same monotonic clock. Use the scoped
`DeadlineService.GetWatermarks` for wrap-up, final and over stages.

For work that used to be spawned from a v2 service with a borrowed runtime,
save a `ServiceTask` in `Service.Start` and await it in `Service.Stop`:

```rust,ignore
let task = context.spawn_service(|worker| Box::pin(async move {
    worker.cancellation().cancelled().await;
    Ok(())
}))?;
// Store task on the service. In Stop, take it out and await task.stop().
```

The worker gets generation-level authority and its own cancellation.
For a yielded direct child process, replace destructor-launched work with
`BackgroundJobs.Register { program, args }` (revision 2). Use the
returned job ID in `WaitForCancellation` and `Complete` as appropriate.
The host supervises admission, cancellation and draining. Keep call-scoped
tokens and borrowed request data within their lifetime. Finish every call
once and join service work before acknowledging generation shutdown.

### Port provider codecs

A v2 `Protocol` could render a complete request from all messages on each
round and decode one SSE frame at a time. In v3 the host owns HTTP and
SSE framing. Keep an encoder cache tied to the returned handle and a
decoder tied to the upstream response.

```text
v2 request: encode(system, tools, all_messages) → complete JSON
v3 request: Encode(encoder?, invalidate, segments)
              → encoder, ordered body_slices[previous_index or bytes]

v2 response: decode(single_sse_frame) → events
v3 response: OpenDecoder → decoder, durable_conduit
             DecodeRead(decoder, data, frame_offsets, eof) → records_emitted
             ReleaseDecoder(decoder)
```

For example, on a history invalidation starting at slot 4, discard cached
history at slots 4 and later before applying replacement segments. Return
an ordered slice list whose concatenated bytes are the full request body.
Only use `previous_index` for a slice from the previous successful encode
on that handle. Release the cache on `ReleaseEncoder`.

For two completed SSE data frames with byte lengths 7 and 12, the read
contains their 19 concatenated bytes and the little-endian `uint32` end
offsets `[7, 19]`. Decode them in order and push typed `DecodeRecord`
payloads to the durable conduit. On backpressure, retain the unsent suffix
until writable. Flush pending events on `eof: true` before releasing the
decoder. The [provider interface reference](native-v3-providers-and-rewrites.md)
covers credentials, model catalog, compaction and OAuth.

### Port domain data and tests

Import pure values such as `SessionId`, `Event`, `Envelope` and
`Projection` from `hya_bundle_sdk` and bundle asset data such as
`bundle::PreparedResource` from the SDK's `bundle` module. To replace a v2
host catalog read returning a full Rust bundle object, request the
`manifest` field in `CatalogReader.GetBundle` and decode its attachment
with `conversion::decode_bundle`. Keep assets declared in `bundle.yaml`
and convert between wire and domain values at handler boundaries.

Replace tests that construct a mock implementation of the v2
`HostRuntime` trait with `TestHost` and a scoped call context. For example,
script the session lookup used above:

```rust,ignore
use hya_bundle_sdk::{Packet, dispatch::host::session_store, test_host::TestHost};
use hya_bundle_sdk::wire::{SessionRef, host::SessionExistsResponse};

let host = TestHost::new("example/mini-agents");
host.script(session_store::SESSION_EXISTS, Ok(Packet::new(SessionExistsResponse {
    exists: true,
})))?;
let context = host.context();
assert!(context.host()
    .call(session_store::SESSION_EXISTS, Packet::new(SessionRef {
        session: session.to_string(),
    }))
    .await?
    .message.exists);
```

Test staged events through `begin`, `scoped_context` and `finish`.
Use a real host to check manifest negotiation, permission enforcement
and multi-bundle composition.

### Verify and publish

Build the v3 library, place it at `runtime.library`, and verify the staged
directory before packing. The [worked SDK example](native-abi.md#build-verify-and-install-the-sdk-example)
runs both directory verification and the conformance profile.

```sh
hya bundle verify ./bundle
hya bundle pack ./bundle ./bundle.hyabundle
hya bundle install ./bundle.hyabundle -y
```

Publish v3 artifacts through Registry v2, discovered at
`/.well-known/hya-registry-v2.json` with routes under `/v2/**`. Registry v1
was deprecated in 0.56.0 (HT-19.2) and remains byte-compatible during the
transition. Official v1 endpoints are scheduled for removal in 0.59.0.
See the [Registry protocol](registry-protocol.md#registry-v1-deprecation-and-sunset).

## Interface definitions

| Migration surface | V3 contract |
| --- | --- |
| Manifest and registration | Schema v2 with `runtime.abi_version: 3`, `library` path, optional `encoding`, capability names and required/optional revision lists. `DescribeResponse` reports the required and optional interfaces by qualified name and minimum revision. |
| Tool calls and effects | `bundle.Tool.Effects` returns per-input footprints. `SubmitBatch` carries authorized items and a completion conduit. `CancelBatch` cancels item tokens. `host.ToolHost.ApplyEffects` returns one outcome per effect ID. |
| Reducer leases | `bundle.Reducer.Init/Apply/Read/Release` transfers a `StateHandle { id, retained_bytes, watermark }`. `Apply` consumes an ordered event batch and returns a dirty flag and optional tool-output overrides. |
| Hook dispatch | `HookRegistration.interests` selects point, mode and filters. Observe records travel on a negotiated conduit. `Hook.Intercept(InterceptRequest)` returns a typed `InterceptResponse`. |
| Stream admission | `host.StreamGovernor.Configure(ConfigureRequest) → Empty`. `total_capacity` and tier counts are positive `uint32` values. `[admission].streams` is a three-integer array in depth order. |
| Jobs and time | C call header carries monotonic deadline, total budget and context token. `DeadlineService.GetWatermarks` returns nanosecond stage boundaries. `BackgroundJobs.Register` takes a program string and repeated string arguments and returns a `uint64` job ID and `uint32` PID. |
| Provider codec | `provider.Protocol.Encode` accepts segments and invalidations. `OpenDecoder` returns decoder and durable conduit IDs. `DecodeRead` takes read data and frame offsets as attachments and returns a record count. Release both handles through their respective RPCs. |
| Registry artifacts | Registry v2 `artifacts[]` selects by target and `abi_major`. V3 uses `abi_major: 3`, optional encoding and interface requirements. V2 entries carry the lockstep digest. |

The [Native ABI reference](native-abi.md#interface-definitions) links the
canonical schemas, and the [v2-to-v3 contract map](abi-v3-contract-map.md)
maps the remaining v2 types to their replacements.
