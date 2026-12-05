# Native ABI v3 compatibility and lifecycle

## Introduction

`check-abi-v3` checks the published Native ABI v3 contract so hosts and bundles
built against different compatible releases can negotiate the same interface
IDs and exchange the same records. The gate checks protobuf field tags and
types, enum values, dispatch assignments, and the C header. The lifecycle ledger
records when interfaces and methods were introduced and when deprecated
assignments can be removed. Bundle authors can inspect the ledger in a running
host with `hya abi info`.

The compatibility matrix loads real libraries to catch errors that preserve the
static schema, such as a missing callback or a change in stream credit handling.
The seeded v3.0 C peer uses protojson and the Rust peer uses protobuf. Both probe
handshake, reverse RPCs, borrowed bytes, slabs, batched conduits, counted streams,
cancellation, and handle release. The current peers also exercise degradation
when optional host capabilities are unavailable.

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

### Run the binary compatibility matrix

From the repository root, use the pinned Rust compiler, a C11 compiler with
POSIX threads, and `xz`. Install the MSRV toolchain to run both compiler directions.

```sh
export CARGO_TARGET_DIR="$PWD/target"
rustup toolchain install 1.91.0 --profile minimal
bash .github/scripts/abi-v3-matrix.sh --fetch-deps
CARGO_NET_OFFLINE=true bash .github/scripts/abi-v3-matrix.sh --cross-compiler
```

Omit `--cross-compiler` to run the seeded, additive, and restricted profiles
with the pinned compiler alone. The matrix builds the seeds once and reuses the
resulting libraries across host profiles. The C header and source and the Rust
source, manifest, lockfile, and compressed wire sources under
`crates/hya-tool-loader/tests/fixtures/abi-v3.0/` are frozen at the v3.0 contract.
Keep those inputs when adding a host revision. The cross-compiler checks load
the Rust peer built with Rust 1.91.0 into the pinned host and the pinned peer into
the Rust 1.91.0 host.

To rerun one forward-degradation case on Linux after the matrix builds its peers:

```sh
target/abi-v3-matrix/current/host --host-profile v3.0-prefix target/abi-v3-matrix/current/rust.so
```

Changes to ABI sources and runtime paths trigger the matrix in CI. The seeded
and cross-compiler checks run offline after dependency fetch. To also cross-run
published kits for Linux x86-64, run the following after the seeded matrix with
GitHub CLI authenticated:

```sh
python3 .github/scripts/abi-v3-release-matrix.py --target x86_64-unknown-linux-gnu
```

The release check takes the newest published v3 kit for each eligible host minor
from the current minor through three minors back, bounded by the checkout's host
version. It loads each kit's C and Rust libraries on the current host and both
current libraries on the kit's standalone host. It verifies the archive against
that release's `ABI-SDK-SHA256SUMS` before each use, including cache hits. CI
caches the standalone kit archives. When there is no eligible kit or release
lookup is unavailable, the rolling check reports a skip. Use `--offline` to skip
release lookup explicitly.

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

**Conformance runner.** `hya-abi-v3-conformance [--host-profile PROFILE] <CDYLIB>`
accepts one compiled reference peer. It exits zero and prints
`ABI v3 conformance passed` on success. A failed probe or rejected handshake
exits nonzero with a diagnostic. Profiles apply to the standalone runner.

| Profile | Host table | Interface offer and expected result |
| --- | --- | --- |
| `full` (default) | Complete | SessionStore revision 1. Batch conduits run in both directions. |
| `additive` | Complete | Simulates SessionStore and CatalogReader revision 2. Existing revision-1 peers still pass. Current peers can enable the optional probe. |
| `v3.0-prefix` | Sized through `log`, with optional tail slots unavailable | SessionStore and CatalogReader revision 1. Current peers return `UNIMPLEMENTED` for batch conduit opens and the optional probe. Unary reverse RPCs, streams, cancellation, and handles still pass. |
| `missing-required` | Complete | Withholds SessionStore. Peers requiring it fail at handshake with `FAILED_PRECONDITION`. |

The seeded matrix also checks that a bundle table missing `call` is rejected,
and that a peer requiring SessionStore revision 2 fails on the restricted
revision-1 host and succeeds on the additive host.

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
