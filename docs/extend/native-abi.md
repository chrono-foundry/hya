# Native Runtime ABI v3

## Introduction

Native ABI v3 lets a compiled bundle add tools, services, providers, hooks,
reducers, drivers and other extensions to Hya. The host loads the library
in-process through a sized C function table, negotiates revisioned
`hya.native.v3` RPC interfaces, and moves high-volume records through batched
conduits backed by host-managed slabs. The library and host can use different
compilers and private executors. The library still has to match the host
target and runs with the host process's privileges.

Retired ABI v2 depended on matching Rust object layouts, dependency features and
Tokio runtime state across the library boundary. Both loaders coexist during
the transition. For new Rust bundles use `hya-bundle-sdk`, which wraps the C
boundary and exposes generated messages, typed handlers and a scoped host
client. C and other languages with C FFI can use `hya_bundle.h` and the same
wire schemas. To port a retired v1 or v2 bundle or replace an installed copy, follow the [Native ABI migration
guide](native-abi-migration.md).

## Usage

### Build, verify and install the SDK example

Download the Rust SDK archive `hya-abi-v3-sdk-<sdk_version>-<target>.tar.gz`
from a Hya release with ABI v3 support. Use a verified archive for your target.
The release provides its digest in `ABI-SDK-SHA256SUMS` and a matching
Sigstore bundle. The SDK archive includes the standalone Cargo workspace,
`Cargo.lock.abi`, and the example source. You need a Rust toolchain and an
installed `hya` on `PATH`. The C11 kit provides a corresponding
[conformance example for non-Rust authors](native-v3-kit.md).

On Linux x86-64, with the SDK archive in the current directory:

```sh
mkdir sdk rust-sdk-example
tar -xzf hya-abi-v3-sdk-0.1.0-x86_64-unknown-linux-gnu.tar.gz -C sdk
(
  cd sdk
  cp Cargo.lock.abi Cargo.lock
  CARGO_TARGET_DIR="$PWD/target" cargo build --locked -p hya-bundle-sdk --example native_v3
)
cp sdk/target/debug/examples/libnative_v3.so rust-sdk-example/
strip -S rust-sdk-example/libnative_v3.so
hya bundle verify --conformance rust-sdk-example/libnative_v3.so
```

Use the filename for your SDK version and target. On macOS, use
`libnative_v3.dylib` in both the commands and the manifest. Conformance runs
the kit's specific test profile, which the packaged example implements.
Directory verification exercises a bundle's own manifest and negotiation.

Create `rust-sdk-example/bundle.yaml` with the example's identity and
interface requirements. Its `Describe` has one reverse requirement
(`SessionStore`), a service, two tools and a stream used by the conformance
runner. The managed tool returns `{"managed":true}`.

```yaml
kind: Bundle
schema_version: 2
identity: { id: example/rust-sdk, version: 0.1.0, publisher: example }
runtime:
  kind: native
  abi_version: 3
  library: libnative_v3.so
  encoding: protobuf
  capabilities: [services, tools]
  required_interfaces:
    - { interface_id: 1, min_revision: 1 }
resources:
  tools:
    - { id: conformance, path: tools/conformance.json }
    - { id: managed, path: tools/managed.json }
```

Stage the tool descriptors, verify the directory and install its package.

```sh
mkdir rust-sdk-example/tools
for tool in conformance managed; do
  printf '{"schema_version":1,"name":"%s","description":"SDK example tool","parameters":{"type":"object"},"entrypoint":{"native":"%s"}}\n' \
    "$tool" "$tool" > "rust-sdk-example/tools/$tool.json"
done
hya bundle verify rust-sdk-example
hya bundle pack rust-sdk-example rust-sdk-example.hyabundle
hya bundle install rust-sdk-example.hyabundle -y
hya bundle info example/rust-sdk
```

To author a bundle, implement `BundleAuthor::describe` for your own
registrations and `BundleAuthor::route` to bind generated dispatch handlers.
Export with `export_native_bundle_v3!(YourBundle, id = "publisher/name", version = "1.0.0")`.
Keep the ID and version synchronized with `bundle.yaml`. Use the SDK and
your own dependencies without linking Hya runtime or v2 ABI crates.
The [Rust SDK guide](rust-bundle-sdk.md) shows a minimal service and
describes the managed tool and reducer adapters.

## Interface definitions

### C entry, call tables and handshake

The kit ships [`hya_bundle.h`](../../crates/hya-native-v3-wire/include/hya_bundle.h).
The single exported symbol has this signature:

```c
hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host,
                                 hya_v3_bundle_table_t *bundle);
```

Both tables start with `uint32_t abi_major`, `uint32_t struct_size` and a
context pointer. The host supplies a zeroed output table with its capacity.
Use ABI major `3`, read and write only complete fields covered by the
advertised sizes, reject a short required prefix, and report the actual
written size. Check optional tail slots with `HYA_V3_HAS_FIELD` and a nonnull
pointer. The host owns both tables. Entry can log. Other host calls start
after entry returns.

| Operation | Contract |
| --- | --- |
| `handshake.Handshake.Describe(Empty) → DescribeResponse` | Side-effect-free bootstrap in the bundle table's encoding. Returns bundle identity, encodings, required and optional reverse interfaces, exports, registrations, concurrency and conduit declarations. Export handles are nonzero and generation-local. |
| `handshake.Handshake.Negotiate(NegotiateRequest) → Empty` | Delivers host release, selected encoding, grants, unavailable optional interfaces, deprecations and named conduit grants. Missing required interfaces or insufficient revisions fail loading. Services start after negotiation. |
| `call` or `invoke` | `hya_v3_call_header_t` carries call ID, numeric interface/method IDs, encoding, monotonic deadline, total budget, authority token, message bytes and attachment table. Dispatch returns promptly and sends one terminal callback, including on rejection. All frames finish before terminal completion. |
| `grant`, `cancel_call`, `cancel` | An `invoke` stream starts with zero item credits. Each frame batch spends its declared item count. `cancel_call` signals by call ID and legacy `cancel` uses the token returned by `call`. Cancellation is advisory and idempotent. The callee still completes the call. |
| `release_handles`, `finish` | Release retired handles. After service stop and terminal callbacks, a successful `finish` acknowledges that no worker will access the host table or context again. |

The call header uses encoding 1 for protobuf and 2 for canonical
protojson. Protobuf and protojson share the same field definitions. In
protojson emit 64-bit integers as decimal strings and ignore additive
unknown fields. Use `AttachmentRef.index` for a zero-based reference into
the enclosing packet's attachment table. For arbitrary JSON, use exact
UTF-8 bytes with media tag `HYA_V3_MEDIA_JSON`. See the
[service binding reference](native-v3-services.md) for typed dispatch and
reverse-call authority.

### Service schemas

The [linked schemas](../../proto/hya/native/v3/) shipped in the kit define
every method number, input and output message, field number, and revision.

| Schema package | Surface |
| --- | --- |
| `hya.native.v3.handshake` | `Describe`, `Negotiate`, interface requirements, grants and deprecations. |
| `hya.native.v3.host` | SessionStore, BundleStorage, TurnRunner, ModelCaller, EventBus, CatalogReader, ExtensionRegistry, DeadlineService, BackgroundJobs, BusyLeases, StreamGovernor, RewriteHost and ToolHost. |
| `hya.native.v3.bundle` | Hook, Service, Admission, Driver, BundleApi, UriHandler, Reducer, CommitObserver, Tool, Rewriter and PostWrite. |
| `hya.native.v3.provider` | Protocol, OAuth and OAuthHost, including incremental request encoding and per-read SSE decoding. |
| `hya.native.v3` and `hya.native.v3.stream` | Common types, typed events, fenced authority, attachment references, filters and streamed records. |

### Batched conduits and slab ownership

Use the `hya_v3_conduit_*` batch slots in `hya_v3_host_table_t`. The
prototype `conduit_open`, `conduit_push` and `conduit_drain` table slots
are reserved on production hosts.

| Slot | Parameters after `ctx` and result |
| --- | --- |
| `conduit_open_batch` | Scoped token, `const hya_v3_conduit_config_t *`, output ID. Declares one direction, delivery class and record kind with session and global byte/record caps. |
| `conduit_push_batch` | ID, header array, length, stride and output counts `consumed`, `dropped`, `conflated`. `TRY_AGAIN` arms a writable edge for the first unconsumed record. |
| `conduit_drain_batch` | ID, session ID, output record array, capacity and output length. Session zero selects round-robin drainage. |
| `conduit_close` | ID and output `undelivered_lossless` count. |
| `conduit_notify` (bundle slot) | ID and edge `READABLE`, `WRITABLE` or `CLOSED`. Schedule work and return promptly. |

A record has kind, flags, nonzero session ID, stream ID, conflation key,
sequence and a slab range. Use **lossless ordered** for durable or terminal
records, **conflatable** for latest state keyed within a session and
stream, and **droppable** for disposable updates. Preserve the
unconsumed suffix on backpressure. A replayable observer uses the durable
log and cursor to recover from a gap.

Allocate payloads with `alloc_batch_buf`. A successful push transfers each
consumed record's slab to the host, which accounts for the entire backing
allocation. Drain transfers an owned slab ID to the reader. Release every
drained ID, even for a skipped record, with `release_batch_buf` or
`release_batch_bufs`. Never free the pointer directly. In RPC callbacks,
borrowed response slices last only through callback return. Owned slabs
last through explicit release. See [batch conduits](native-v3-conduits.md)
for readiness, delivery classes and exact record layouts.

### Revisions and deprecation

Use `hya abi info --json` to inspect offered interfaces. In `bundle.yaml`,
`required_interfaces` and `optional_interfaces` contain
`{ interface_id: u32, min_revision: u32 }` entries. Match them by interface
and minimum revision to `Describe.requires` and `Describe.optional`,
which use qualified interface names. Gate optional methods at the revision
that introduced them, for example with `CallContext::has_interface(id, revision)`.

Adding a method or field bumps the interface revision. Older peers skip
unknown fields and report `UNIMPLEMENTED` for unsupported methods. C table
tails grow by appending fields under `struct_size`. Interface IDs, method
IDs and protobuf field numbers are never reused.

Deprecating a method or field bumps its interface revision and publishes
`Deprecation { interface, method_id, field_path?, removed_after }` in
`Negotiate`. The `removed_after` release is at least three minor host
releases after the deprecation release. Removal can start in the first
release after that window. Incompatible changes to C signatures or to
call, status, slab or conduit semantics require a new ABI major.
