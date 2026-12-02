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
cargo run -p xtask -- check-native
cargo test -p xtask -p hya-native-v3-wire -p hya-tool-loader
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
CI uses the pull request base or the commit before a push.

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
