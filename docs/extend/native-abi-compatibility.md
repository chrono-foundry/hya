# Native ABI v3 compatibility and lifecycle

## Introduction

`check-abi-v3` checks the published Native ABI v3 contract so hosts and bundles
built against different compatible releases can negotiate the same interface
IDs and exchange the same records. The gate checks protobuf field tags and
types, enum values, dispatch assignments, and the C header. The lifecycle ledger
records when interfaces and methods were introduced and when deprecated
assignments can be removed. Bundle authors can inspect the ledger in a running
host with `hya abi info`.

## Usage

Run the gate from a source checkout. Once Cargo dependencies are cached, it
works offline in a depth-one checkout without Git tags. It uses the workspace's
vendored `protoc` and the host C11 compiler.

```sh
CARGO_NET_OFFLINE=true cargo run -p xtask -- check-abi-v3
hya abi info
hya abi info --json | jq '.interface_table[] | select(.name == "hya.native.v3.host.SessionStore")'
```

To add a method, assign a new method ID, raise the interface revision, and
record the method's introduction revision and host minor release in the ledger.
Run `cargo run -p xtask -- gen-native` to refresh the C dispatch definitions,
descriptor lock, and Rust bindings. Run both `check-abi-v3` and `check-native`
before publishing the change.

For example, a method deprecated in host `0.55.0` can set `remove_after` to
`0.58.0` or later. With `0.58.0` as the deadline, keep its RPC live through
`0.58.x`. Starting with host `0.59.0`, delete the RPC, set `retired` to `true`
on its ledger row, and regenerate the bindings. Keep the retired row
permanently. Retirement of an interface also retires its scoped method IDs.
Keep its schema messages and wire assignments compatible.

### Refresh the compatibility baselines

For compatible protobuf additions, update the ledger and run
`cargo run -p xtask -- gen-native`. Verify the schema against the previous
baseline with `check-abi-v3` before refreshing `baseline.pb`:

```sh
cp proto/hya/native/v3/descriptor.lock crates/xtask/src/abi_v3/baseline.pb
```

Keep the ledger's reservations and tombstones across refreshes.

For an additive C vtable change, append slots in `hya_bundle.h` and its
matching Rust type. Preserve existing slot signatures, order, offsets and
fixed prefixes. Read each new optional slot only when `struct_size` covers it.
After reviewing the header diff against the published signature, apply the
same declaration additions to `crates/xtask/src/abi_v3/signature.h`. The
generated dispatch ID block stays out of the signature. Add the new slots
to the layout assertions in `crates/xtask/src/abi_v3/c_layout.rs`.

For a combined protobuf and C change, verify the protobuf additions against
the previous `baseline.pb` after updating the C signature, then copy the new
descriptor lock. Run `check-abi-v3` and `check-native` with the refreshed files
and include the baseline changes with the contract changes.

## Interface definitions

**Gate.** `cargo run -p xtask -- check-abi-v3` takes no arguments. It exits
with status zero for a compatible contract and prints the interface and method
counts. It exits nonzero with a diagnostic for a compatibility violation or
invalid input. It recompiles the checked-in schemas and compares the
`FileDescriptorSet` with `baseline.pb`. The C signature in
`crates/xtask/src/abi_v3/signature.h` records published declarations, including
the order and types of vtable slots. The gate also compiles C11 assertions against
the Rust sizes, alignments, offsets, and fixed v3.0 prefixes, and verifies that
the C dispatch macros match the compiled protobuf assignments.

**Ledger.** `crates/hya-native-v3-wire/src/lifecycle.json` contains
`interfaces` (an array) and `reserved_fields` (an object keyed by fully qualified
protobuf message name with arrays of positive field-tag integers). Each reserved
tag must also appear in a protobuf `reserved` declaration. Each interface row
has a fully qualified string `name`, a positive unsigned 32-bit `id`, a
positive unsigned 32-bit current `revision`, and a `methods` array. Method rows
use the same fields with an unqualified method name, an ID scoped to the
interface, and the interface revision in which the method appeared.

Both row types require `introduced_in` and accept optional `deprecated_in`
and `remove_after` strings in `0.<minor>.0` form. The latter two are set together.
`remove_after` is the last host minor that must carry the assignment and must
be at least three host minors after `deprecated_in`. Removal requires a host
minor strictly greater than `remove_after`. The optional boolean `retired`
defaults to `false` and records removal. The gate takes the current host minor
from `versions.toml`, so the clock advances with a host release bump.

**CLI.** `hya abi info [--json]` prints the running host's ABI identity and a
table with interface rows and indented method rows. The JSON output also has an
`interface_table` array with the same nesting. Each row exposes `name`, `id`,
`revision`, `introduced_in`, `deprecated_in`, `remove_after`, and `status`.
Unset dates are JSON `null` and display as dashes in text. The status is
`active`, `deprecated`, `removable`, or `retired` and uses the running host's
minor version. Methods on retired interfaces report `retired`. The existing
JSON `interfaces` and `revisions` maps contain live interfaces, keyed by their
fully qualified names.
