# Native ABI v3 service bindings

## Introduction

The Native ABI v3 service bindings let a host and native bundle invoke typed
control RPCs through the C tables in `hya_bundle.h`. Protobuf files under
`proto/hya/native/v3/` define host operations, bundle registrations and
callbacks, bootstrap negotiation, and provider operations. The generated
bindings live in the R0 `hya-native-v3-wire` crate and can be used by both
sides. Rust types stay on their own side of the C boundary.

See the [contract map](abi-v3-contract-map.md) for the service inventory and
the [Native ABI v3 ADR](../architecture/native-abi-v3.md) for the C table,
ownership, and transport rules.

## Usage

Use a generated method constant on the caller and implement its service's
`Handler<C, A>` on the peer. With a loaded bundle, a host can call
`bundle.Service.Health` using the granted service handle and the negotiated
encoding.

```rust,ignore
use hya_native_v3_wire::{
    dispatch::bundle::service,
    rpc::Packet,
    wire::bundle::ExportRef,
};
use hya_tool_loader::CallOptions;

let options = CallOptions {
    interface_id: service::ID,
    method_id: service::HEALTH.id.method,
    encoding: loaded.encoding as u32,
    deadline_mono_ns: 0,
    budget_ns: 0,
    context_token: 0,
};
let reply = loaded.client()
    .call(service::HEALTH, options, Packet::new(ExportRef { handle }))
    .await?;
assert!(reply.message.healthy);
```

On the receiving side, route by the header's interface ID and call the
corresponding generated `dispatch` with the negotiated revision, method ID,
encoding, and encoded packet. In the Rust bundle runtime, move the packet
out with `Request::take_packet` and convert the dispatch result into
`Response` with `.into()`. A bundle handler can make a typed reverse call
with `request.call_host_typed(method, packet).await`. On the host, a
`HostRpc` dispatcher can pass `Incoming` as its handler context and convert
the generated dispatch result into a loader `Reply` with `.into()`.

Run these commands from the repository root after editing the schema.

```sh
export CARGO_TARGET_DIR="$PWD/target"
cargo run -p xtask -- gen-native
CARGO_NET_OFFLINE=true cargo run -p xtask -- check-abi-v3
cargo run -p xtask -- check-native
cargo test -p xtask -p hya-native-v3-wire -p hya-tool-loader -p hya-backend --features xtask/codegen
```

`gen-native` uses vendored `protoc` and writes the Rust bindings, C
dispatch ID block, and `proto/hya/native/v3/descriptor.lock`. It checks
compatibility against the existing lock before writing and embeds an
identical descriptor at `crates/hya-native-v3-wire/src/gen/descriptor.bin`.
`check-native` verifies both copies, the Rust sources, and the C header
by regenerating into a temporary directory. It also uses the lock from
`HEAD` when present. For a branch whose candidate lock is already
committed, pass an independent baseline, for example
`cargo run -p xtask -- check-native --baseline origin/main`.
`--baseline` accepts a descriptor file or a Git ref containing the lock.
CI runs the offline `check-abi-v3` gate against the in-tree protobuf and
C baselines, then runs `check-native` for generated-file drift. See
[Native ABI v3 compatibility and lifecycle](native-abi-compatibility.md).

## Interface definitions

- **Method identity.** Each service declares a nonzero `interface_id`.
  Each method declares a nonzero `method_id` local to that service.
  The optional `interface_revision` and `introduced_in` are `uint32`
  options with an effective default of 1. A new method on an existing
  service gets a greater method ID and is introduced in a newer interface
  revision. Existing IDs, method signatures, field tags, and field
  definitions retain their assignments. Add new fields after existing
  field tags. The descriptor lock is a binary protobuf `FileDescriptorSet`
  and includes the dispatch options. The `.proto` files specify each method's
  exact request and response types.
- **Rust callers and dispatchers.** Each service module in `dispatch`
  exposes `ID: u32`, `REVISION: u32`, a typed `Method<Input, Output>` per
  RPC, and `Handler<C, A>`. `C` is the local caller context and `A` is the
  transport's attachment type. `Method::call` takes the ABI encoding number,
  a `Packet<Input, A>`, and a transport function accepting `MethodId`
  and `Encoded<A>`. The function returns a future resolving to
  `Result<Encoded<A>, CallError>`. `dispatch` takes the handler, context,
  served revision, method ID, encoding, and encoded packet. An unknown
  method, a method newer than the served revision, or an unimplemented
  handler returns `UNIMPLEMENTED` (12).
- **Encoding and attachments.** `Packet<M, A>` holds a message and
  ordered `Vec<A>`. `attach` returns an `AttachmentRef` with a zero-based
  `uint32 index`. `attachment` checks the index against the packet's table.
  Each request, frame batch, and terminal reply has its own table.
  `Packet::encode` and `Encoded::decode` transform the message and carry
  the table through unchanged. Protojson uses protobuf field names in
  lower camel case unless a field declares a specific JSON name. It writes
  signed and unsigned 64-bit integers as decimal strings and accepts exact
  integer literals on decode. Unknown JSON keys are ignored. User JSON
  attachments keep their original UTF-8 bytes.
- **Counted frames.** `FrameBatch<M, A>` pairs a packet with a nonzero
  `u64` item count. `Incoming::send_typed_frame` and
  `Request::send_typed_frame` encode a batch and hand its count and packet
  to the existing transport. The host starts a typed counted call with
  `V3Client::invoke_counted(method, options, packet, on_frame)`. Its
  callback receives `Result<FrameBatch<F, Attachment>, CallError>` in order.
  Use `call.grant(2)?` to grant item credits and `call.wait().await?` to
  obtain the typed terminal reply. A bundle uses
  `request.call_host_counted(method, packet, initial_credits, on_frame).await`.
  The initial count is a `NonZeroU64` and the callback returns a `u64`
  count of additional credits after consuming a typed frame. Reverse
  callbacks run on the bundle executor. Credit is charged per item before
  delivery. Terminal callbacks consume zero credits. Services that
  return a `ConduitRef` use the conduit byte-credit rules for their
  separate data plane. Model stream admission stays in the host.

## Host runtime services

Native v3 bundles request the seven `hya.native.v3.host` interfaces below in
`handshake.DescribeResponse.requires` or `optional`. The application registers
them for installed and project bundle generations. The host binds each
dispatcher to the bundle's authenticated identity and uses the same runtime
and durable store as the rest of the application. Package verification can
negotiate the same interfaces before a live session runtime exists.

| Service | ID | Methods in order of ID |
| --- | ---: | --- |
| `SessionStore` | 1 | `SessionExists`, `ReadEvents`, `AppendEvents`, `AppendExtensionEvent`, `ReadProjection`, `ReadExtensionState`, `SessionMetadata`, `RuntimeOwnerId`, `FindSessionsWithExtension`, `StageExtensionEvent`, `AppendBatch`, `ProjectChanges`, `AllowedWorkspaceRoots` |
| `BundleStorage` | 2 | `GetTransientState`, `SetTransientState`, `SubscribeTransientState`, `GetState`, `PutState`, `AcquireClaim`, `RenewClaim`, `ReleaseClaim`, `ReadClaim`, `ListClaims` |
| `TurnRunner` | 3 | `RunTurn`, `RunTurnWithAdmission`, `StopFencedSidecar`, `SpawnSessionAndRun`, `CancelTurn`, `TurnStatus`, `UserText`, `DrainCause` |
| `ModelCaller` | 4 | `Complete`, `Stream`, `CompactWindow`, `ResolveModelRoute`, `ModelCatalog` |
| `EventBus` | 5 | `Subscribe`, `PublishExtension` |
| `CatalogReader` | 6 | `GetAgent`, `GetBundle`, `BundleConfig`, `GlobalConfig`, `ResolveScopeCatalog`, `AgentCallOptions`, `AuthorizeAgentRun`, `AuthorizePermission` |
| `ExtensionRegistry` | 7 | `HasBundle`, `InvokeBundleApi`, `HasHook`, `InvokeHook` |

The [host schema](../../proto/hya/native/v3/host.proto) defines all request and
response fields. The host caps encoded requests, replies and counted frames
at 65,536 bytes in either encoding. Record-local attachments carry large
bodies outside that bound. `RewriteHost` replies are exempt: `Measure` lists
every part of the scoped transcript and the smallest `ReadTranscript` page is
one whole message. Requests to `RewriteHost` keep the cap. JSON attachments use UTF-8 and the JSON media tag.
Transcript text over 1,024 UTF-8 bytes uses a text attachment. A dense
transcript row can carry its encoded `Message` in `ProjectedMessage.message_body`.
References inside that message use the containing packet's attachment table.
`AttachedEvent` carries large or legacy durable records as a JSON attachment
and may appear in replay and observer responses.

### Read and page a transcript

`ReadProjection` defaults to session metadata and the durable sequence.
Select `messages` to read text and tool names with their phases. To request
individual part types, use `messages.text`, `messages.tools`,
`messages.tool_bodies` or `messages.reasoning`. Select `extensions` for the
caller's state and any explicitly named `observe_bundles`, or use
`ReadExtensionState` with a bundle ID and an optional JSON field mask.
Both projection replies report their durable revision. Use
`before_message_id` and `after_message_id` for exclusive transcript bounds.
A `tail` is a separate range selector. Page limits default to 32 and clamp
to 32. Echo `next_cursor` with the same query. A transcript revision change
invalidates the cursor, so restart from the desired message boundary.

```rust,ignore
use hya_native_v3_wire::{
    dispatch::host::session_store, rpc::Packet, wire::{FieldMask, Page},
    wire::host::ReadProjectionRequest,
};

let mut query = ReadProjectionRequest {
    session,
    field_mask: Some(FieldMask { paths: vec!["messages".into()] }),
    page: Some(Page { limit: 16, cursor: Vec::new() }),
    ..Default::default()
};
loop {
    let page = request.call_host_typed(
        session_store::READ_PROJECTION, Packet::new(query.clone())
    ).await?;
    let view = page.message.projection.as_ref().unwrap();
    for row in &view.messages {
        render_row(row, &page.attachments);
    }
    if view.next_cursor.is_empty() {
        break;
    }
    query.page.as_mut().unwrap().cursor.clone_from(&view.next_cursor);
}
```

`ReadEvents` reads an exclusive `after` and inclusive `through` range.
Continue at `next_after` while retaining the same upper bound.
`ProjectChanges` accepts a project, minimum timestamp, exclusion session
and a limit of up to 200 before paging its two newest-first lists.
Batch mutation requests accept up to 32 entries across their lists.

### Counted streams and callbacks

Use `Request::call_host_counted` for model streaming, event subscriptions and
transient-state watching. Each delivered item consumes one credit. Return
credits from the callback as you consume frames. The ordinary call terminal
completes the stream, and cancellation drops the host receiver. These
counted calls return an empty response with the conduit field absent. The
event bus can replay from `after_seq` for a single selected session before
tailing live events. A lagged non-droppable subscriber receives `DATA_LOSS`
and can resume using its last durable sequence. Transient watches begin with
the current value, then conflate updates while awaiting credit.

For `RunTurnWithAdmission`, export an `Admission` handle (interface 106) in
`Describe` and supply it in the turn request. The host calls `Admit` after
taking the turn lease and waiting for any fenced sidecar. Return the ID of
the admitted durable prompt, or omit it to decline the turn. The callback
can reenter the host. An occupied `IF_IDLE` turn rejects before admission.

`StageExtensionEvent` requires the context token of a host call bound to an
active tool-result transaction. The host inserts the event with the tool
result. An optional `receipt_id` names an exported `CommitObserver` handle
(interface 111). The host invokes `Committed` only after the transaction
commits. The staging token expires with the originating call.

### Namespace and fence rules

Mutations to bundle state, claims and extension events require the matching
bundle identity. Read-only observation preserves the existing host semantics.
The shared session fence namespace is `hya.session.turn_fence` on v3 and
uses the existing `hya/session-fence` storage namespace. Fence acquisition
requires `metadata.holder` equal to the caller. Renewing or releasing a
fence also checks the live holder. Turn and append fences must match the
active owner and epoch. Fence release ends its kept sidecar. The host also
tears down kept sidecars when sessions close through archive or deletion.

A successful native peer API may return `BundleApiResult.prepared_event_offers`
as typed items alongside its response body. The host resolves the offer's
owner from the routed peer and returns the exact event, target session and
`PreparedEventCapability` to the caller. To commit it, include the capability
on the corresponding `AppendBatch.events` entry. Capabilities belong to the
calling bundle generation, authorize one exact event on one target session
and are consumed on a validated commit attempt. An abandoned capability can
be released with the C host handle-release function. Arbitrary JSON response
bodies carry no event authority.

## Bundle exports and scoped tools

### Introduction

Installed native bundles can serve background work, run headless drivers,
mount BundleApi endpoints, resolve custom URIs, and execute tools across
the v3 table. A service acquires a host lease before owning session work
and releases it when that work drains. The first and last leases update
session and Project busy state even when the service emits no transcript
event. The host retains admitted tool calls and their file reservations
until the peer acknowledges completion.

### Usage

Declare ABI v3 and the capabilities used by the library in the manifest.

~~~yaml
runtime:
  kind: native
  abi_version: 3
  library: libexample.so
  capabilities: [services, drivers, schemas, apis, tools]
resources:
  tools: [{ id: format_note, path: tools/format_note.json }]
cli:
  - { name: example-echo, api: echo, database: false }
~~~

Describe named services and drivers in `exports`. Supply endpoint, URI and
tool descriptors in `registrations` with their owning handle. Request
`hya.native.v3.host.BusyLeases` revision 1 and
`hya.native.v3.host.ToolHost` revision 2 when the bundle needs those methods.
A tool with `effects: { effect_class: workspace_write, write_set: ["/path"] }`
can call `ApplyEffects` with `reserve_files` for the path it received in the
`path` argument. After writing, send `post_write` with the returned
reservation token, read back the normalized file, and send
`release_reservation`. The host gets the tool's input schema from the
descriptor's `parameters` object and applies its declared permission class.

For an installed bundle named `acme/example` serving POST `/echo`, HTTP
and read-only CLI commands can target the same Global endpoint. A CLI
command with `database: read` or `database: false` names it with `api: echo`.

~~~sh
curl -X POST http://localhost:8080/v2/bundles/acme%2Fexample/api/echo \
  --data '{"sequence":18446744073709551615}'
~~~

An equivalent gRPC request sets `InvokeGlobalBundleApiRequest.body_json`
to those UTF-8 JSON bytes and reads the reply's `body_json`. The read-only
CLI invokes Global endpoints against its read-only catalog runtime without
starting native services. A database-free command targeting a Session endpoint
opens an in-memory session. A read-only database command requires Global scope.

### Interface definitions

| Interface | ID and revision | Request and reply |
| --- | --- | --- |
| `bundle.Service` | 101, rev 1 | `Start(ExportRef) → Empty`, `Stop(StopRequest) → Empty`, `Health(ExportRef) → HealthResponse`, `CancelSession(ServiceSession) → CancelSessionResponse`, `WaitSessionIdle(ServiceSession) → Empty`. The two session methods are optional: the host treats `UNIMPLEMENTED` as a service with no session work (`signalled = false`, already idle). |
| `host.BusyLeases` | 10, rev 1 | `Acquire({service_handle, session}) → {lease}` and `Release({lease}) → Empty`. Each lease belongs to the live service and its generation. Stop retires remaining leases. |
| `bundle.Driver` | 103, rev 1 | `Run({handle, session, agent?, model?, workdir, args?, read_only}) → {stdout, stderr, exit_code}`. `args` refers to a JSON attachment. |
| `bundle.BundleApi` | 104, rev 1 | `Handle({handle, api, method, scope, path, path_params, query, body?, session?}) → BundleApiResult`. Bodies use JSON attachments. Requests are limited to 512 KiB. Status is 200–599. An absent or JSON `null` reply body renders as empty. gRPC retains its legacy `body` field and preserves exact integers through `body_json`. |
| `bundle.UriHandler` | 105, rev 1 | `Read(UriReadRequest) → {body, media_type, metadata?}` and `Write(WriteRequest) → {result}`. Requests carry the scheme URI and `UriContext` (session, actor fence and workdir). Write accepts a UTF-8 text attachment. |
| `bundle.Tool` | 108, rev 2 | Revision 1 returns inline completions from `SubmitBatch({handle, calls})`. For revision 2 registrations, the host sets `completion_conduit` when submitting calls for lossless terminal delivery. Revision 2 adds `Effects` and `CancelBatch`. See [Native ABI v3 tool batches](native-v3-tools.md). |
| `host.ToolHost` | 13, rev 2 | `ApplyEffects`, `ListNested`, `CallNested`, `WorkspaceState`, `RunAgent`, `ReadSkill`, `ReadContext`, `StoreArtifact`. Method 7 returns the captured `ToolCallContext`. Method 8 takes `{media_type, body}` with a UTF-8 attachment and returns `{uri}`. |

Put the item's `context_token` in the C header on every reverse ToolHost
call. The token expires at terminal completion. `ApplyEffects` reports a
completion per effect in request order. `permission` and `ask` reach the
call's permission and interaction planes. URI effects use its artifact,
skill, and custom scheme router. `ReadSkill` resolves a named skill from
the bound catalog, and `ReadContext` exposes ParentSession and the
authorized AgentRoster. PostWrite requires a covered path and a live
reservation token from this call. Nested tools inherit the original
caller's view and actor claim and execute through the engine's after-hooks
and staged events. A nonzero `staging_token` also authorizes
`SessionStore.StageExtensionEvent` for the originating result transaction.

The [bundle schema](../../proto/hya/native/v3/bundle.proto) and
[host schema](../../proto/hya/native/v3/host.proto) specify the complete wire
messages and field numbers.
