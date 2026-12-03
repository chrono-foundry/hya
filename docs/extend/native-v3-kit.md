# Native ABI v3 conformance kit

## Introduction

Use the kit to build and verify a Native ABI v3 reference bundle with a C11
compiler and POSIX threads. The C reference uses protojson for control calls
and transfers data through the same attachment and conduit interfaces as a
protobuf peer. Bundle authors can use the header and schemas from C, Zig, Go,
or another language with C ABI support.

The packaged runner executes a shared conformance profile against a compiled
library. The workspace runs that profile against both the C protojson peer
and a Rust protobuf peer. Both prebuilt peers ship in the kit so the
[compatibility matrix](native-abi-compatibility.md#run-the-binary-compatibility-matrix)
can run them on later hosts.

## Usage

Download `hya-abi-v3-kit-<abi_semver>-<target>.tar.gz` for your host target
from a release. The release lists its SHA-256 in `ABI-SDK-SHA256SUMS` and
also in `SHA256SUMS` for host releases. Each archive has a matching
`.sigstore.json` Cosign bundle.

Extract the kit into an empty directory and use the system compiler. The
following example uses the Linux x86-64 asset and runs entirely from the kit.

```sh
tar -xzf hya-abi-v3-kit-3.0.0-x86_64-unknown-linux-gnu.tar.gz
cc -std=c11 -Wall -Wextra -Werror -shared -fPIC -pthread conformance.c -o conformance.so
./hya-abi-v3-conformance ./conformance.so
```

With `hya` installed, `hya bundle verify --conformance ./conformance.so`
runs the same checks. Point either command at your own library after it
implements the [conformance profile](#conformance-profile). Both commands
load and execute native code with your user's permissions in a supervised
child process. Use libraries you trust.

## Interface definitions

### Archive and wire encoding

| Archive entry | Contract |
| --- | --- |
| `hya_bundle.h` | Native ABI major 3 entry symbol `hya_v3_entry`, host and bundle tables, status codes, attachment descriptors, and `hya_v3_conduit_*` operations. |
| `proto/hya/native/v3/` | Native v3 protobuf schemas, stable interface and method IDs, interface revisions, and the descriptor lock. |
| `conformance.c` | C11 implementation of the profile. It uses the adjacent header and the system C and POSIX threading libraries. |
| `conformance-c.so` and `conformance-rust.so` | Target-specific prebuilt protojson and protobuf reference peers. On macOS the suffix is `.dylib`. |
| `hya-abi-v3-conformance` | Target executable accepting `[--host-profile PROFILE] <CDYLIB>`. It prints `ABI v3 conformance passed` and exits zero on success. Failure prints a diagnostic and exits nonzero. See the [host profiles](native-abi-compatibility.md#interface-definitions). |

Release tooling uses `cargo run -p xtask -- package-abi-v3-kit --out DIR --runner PATH --rust-fixture PATH`.
The two paths identify the target-built runner and Rust reference library.
The packager compiles the C reference library with `cc` and writes the kit to
`DIR`.

The filename uses the release's aggregate ABI SemVer. Check
`HYA_V3_ABI_MAJOR` in the header and negotiate service interface revisions with
`Describe` and `Negotiate` at runtime.

Set `bootstrap_encoding` to `HYA_V3_ENCODING_PROTOJSON` for a JSON bootstrap,
and advertise `ENCODING_PROTOJSON` in `DescribeResponse.encodings`. For each
subsequent call, use the negotiated encoding in the call header. The host
prefers protobuf when the peer offers both encodings. A peer that offers
protojson alone negotiates protojson.

Encode 64-bit protobuf scalars as decimal strings in protojson. Decoders
accept decimal strings and exact JSON integers. For example, a `SessionFence`
can contain `"epoch":"18446744073709551615"` and
`"expiresAtMillis":"-9223372036854775808"`. Ignore unknown additive JSON keys
in either direction. Apply the schema to known fields.

An `AttachmentRef` selects a zero-based entry in its record's attachment
table. `{}` is a present reference to index zero in protojson. For arbitrary
JSON such as tool arguments and results, use the UTF-8 document bytes tagged
`HYA_V3_MEDIA_JSON`. The control codec preserves the attachment bytes, so
integer precision and whitespace survive transport. Conduit records carry
binary headers and slab ranges through `hya_v3_conduit_*` in both encodings.
The host transfers ownership of the same slab allocation across the conduit.

### Conformance profile

The runner checks wrong-major and short-table rejection, whole-field table
writes, reentrant host calls, callback ordering, stream credits, cancellation,
handle release, slab ownership, and the batched conduit operations. A callback
wait has a five-second deadline and the whole child run has a 15-second limit.

- `Describe` requires `hya.native.v3.host.SessionStore` revision 1 and exports
  `hya.native.v3.bundle.Service` (ID 101, handle `18446744073709551615`) and
  `hya.conformance.Stream` (ID 4096, revision 1). Register the tool schema
  named `conformance`. Handles are nonzero. `Negotiate` rejects a missing
  SessionStore grant and accepts a grant at or above the declared revision.
- `Service.Start`, `Health`, `Stop`, `CancelSession`, and `WaitSessionIdle`
  use `bundle.proto`. Health is true after Start and false after Stop.
  Cancelling session `idle` returns `signalled: false`, and waiting on it
  returns success. After `release_handles`, Health, tool submission, and
  stream invocation return `NOT_FOUND` for the released handles.
- `Tool.SubmitBatch` receives one item with an attachment at index zero.
  For `check`, forward the item's context token to
  `SessionStore.SessionExists` with session `conformance`. The test host
  reenters Health before it replies. Echo the input attachment byte for byte
  in a host-allocated slab tagged `HYA_V3_MEDIA_JSON`. Return a completion
  for `check` with an output reference to attachment zero. For
  `reverse-error`, use session `conformance-error` and propagate `ABORTED`.
  For `wait`, stay pending and reject a second submit with
  `RESOURCE_EXHAUSTED`. Both the C table's `cancel_call` and
  `Tool.CancelOperation` must cause one `CANCELLED` terminal completion
  when applied to separate `wait` calls.
- All methods below use interface ID 4096. Method 1 emits two frames with a
  two-item credit charge each, then returns `Empty` with no attachments.
  A second run is cancelled after frame one. For protobuf, each frame is a
  message with `repeated uint32 items = 1`. For protojson the shape is
  `{"items":[1,2]}` for the first and `{"items":[3,4]}` for the second.

| Method | Request → reply | Behavior |
| --- | --- | --- |
| 1 | `bundle.ExportRef` → `Empty` | Credit-controlled stream. |
| 2 | `SessionFence` → `SessionFence` | Echo the known fields. The runner sends extreme signed and unsigned values with additive fields. |
| 3 | `bundle.ExportRef` → `ConduitRef` | Open a bundle-to-host conduit and push both records before replying. |
| 4 | `bundle.ExportRef` → `ConduitRef` | Open a host-to-bundle conduit, then let the host fill it. |
| 5 | `ConduitRef` → `Empty` | Observe the readable edge, drain both records, release the slab, and close the conduit. |
| 6 | `ConduitRef` → `Empty` | Close the bundle-to-host conduit after the host has drained it. |

Use lossless ordered conduits, record kind 1, and session ID 1. The batch
contains sequence `18446744073709551614` with bytes `ff 00 c0` in a slab
range starting at offset 1, followed by sequence `18446744073709551615` with
no payload. The runner checks the same allocation address before transfer
and after drain in both directions. Under the `v3.0-prefix` profile, methods
3 and 4 return `UNIMPLEMENTED` when the host table lacks the batch slots.

Reference peers that declare CatalogReader revision 2 as optional also expose
method 7 on interface 4096. It takes `bundle.ExportRef` and returns `Empty`
when that revision is granted or `UNIMPLEMENTED` otherwise.
