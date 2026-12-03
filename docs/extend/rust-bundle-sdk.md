# Rust bundle SDK

## Introduction

`hya-bundle-sdk` lets a Rust native bundle implement the ABI v3 service traits
and export one C entry point. The host and bundle can use different stable Rust
compilers. The SDK has independent SemVer and links only the generated v3 wire
crate from the host workspace. It gives each generation a Tokio executor with
one worker (two when `DescribeResponse.concurrency` is `Concurrent`), contains
unwinds in the ABI shims, and owns the borrowed callback and slab lifetimes.

## Usage

Add `hya-bundle-sdk` from the source checkout to the bundle's dependencies and
build a `cdylib` with unwinding enabled. A bundle needs its own Cargo package
version and the ID and version from its prepared bundle manifest.

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
hya-bundle-sdk = { path = "../hya/crates/hya-bundle-sdk" }
```

This example registers a service with a health endpoint. The loader calls
`Health` with handle 1 and reads the `healthy` flag.

```rust
use hya_bundle_sdk::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
use hya_bundle_sdk::dispatch::bundle::service;
use hya_bundle_sdk::wire::bundle::{ExportRef, HealthResponse};
use hya_bundle_sdk::wire::handshake::{DescribeResponse, Export};

struct Example;

impl BundleAuthor for Example {
    fn new() -> Self { Self }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service::ID,
                revision: service::REVISION,
                handle: 1,
                name: "example".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bundle_sdk::register_interface!(router, service);
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<ExportRef, AttachmentData>,
    ) -> Result<Packet<HealthResponse, AttachmentData>, CallError> {
        Ok(Packet::new(HealthResponse { healthy: true, ..Default::default() }))
    }
}

hya_bundle_sdk::export_native_bundle_v3!(Example, id = "example/health", version = "0.1.0");
```

A long-lived service implements `start` and `stop`. Start the worker with
`CallContext::spawn_service`, keep its `ServiceTask`, and await `task.stop()`
when the host calls `Stop`. The worker receives its own cancellation token
and generation-level host authority. The host starts services after a
successful handshake. Put the library in the bundle
package and declare its capabilities in `bundle.yaml`.

```yaml
runtime:
  kind: native
  abi_version: 3
  library: libexample.so
  capabilities: [services]
```

The [conformance example](../../crates/hya-bundle-sdk/examples/native_v3.rs)
adds start/stop, a reentrant reverse call, and a counted stream. The production-loader test also exercises a managed tool
batch with backpressure, cancellation, and panic containment. From the hya
checkout on Linux, build it with the SDK's MSRV and load it into the conformance
harness compiled with the workspace's pinned compiler.

```sh
CARGO_TARGET_DIR="$PWD/target" cargo +1.91.0 build --locked -p hya-bundle-sdk --example native_v3
CARGO_TARGET_DIR="$PWD/target" cargo run --locked -p hya-tool-loader \
  --bin hya-abi-v3-conformance -- target/debug/examples/libnative_v3.so
HYA_V3_CONFORMANCE_LIBRARY="$PWD/target/debug/examples/libnative_v3.so" \
  CARGO_TARGET_DIR="$PWD/target" cargo test --locked -p hya-tool-loader \
  --lib sdk_example_uses_real_tool_conduit -- --ignored
```

In a unit test, use `TestHost::new("example/health")` and pass
`&host.context()` to a handler. `host.script(method, reply)` queues a typed
reply or terminal failure. To stage events, open a transaction with
`host.begin()`, call the tool with `host.scoped_context(token, deadline, budget)`,
then choose `host.finish(token, true)` to commit or `host.finish(token, false)`
to abort. The commit observer sees receipts in staging order after the log
becomes readable.

## Interface definitions

| Rust surface | Contract |
| --- | --- |
| `BundleAuthor`, `Router`, `export_native_bundle_v3!` | `describe()` returns exports, registrations, interest declarations, and required/optional reverse revisions. `negotiate(&NegotiateRequest)` receives granted revisions, encodings, and conduit IDs. Route each runtime interface using `register_interface!` or the corresponding managed tool/reducer wrapper. Each exported handle is nonzero and stays valid until release. |
| `dispatch::{bundle,host,provider}` and `wire` | Re-export the generated 28-interface, 119-method contract. A handler takes `(&CallContext, Packet<Request, AttachmentData>)` and returns a future resolving to `Result<Packet<Response, AttachmentData>, CallError>`. Use the message's zero-based attachment references with its enclosing packet. |
| `CallContext::host()` | Returns a scoped client. `call(Method<I, O>, Packet<I, AttachmentData>)` returns `Result<Packet<O, AttachmentData>, CallError>`. Reverse calls inherit the context token, deadline and budget and require a negotiated interface. Staged tool RPCs use `CallContext::staging_token()`. |
| `HostRuntime::configure_stream_governor(ConfigureRequest)` | Sets `total_capacity: u32` and `tiers: Vec<StreamTier>`. Each tier has `min_depth: u32`, optional `max_depth: u32`, `capacity: u32`, and `reserved: u32`. Configure depths 0, 1, and 2+ with positive capacities. Each tier reserves its full capacity and `total_capacity` is their sum. The host applies the policy locally to each stream. |
| `Conduit`, `ConduitBatch` | `open_conduit(ConduitConfig)` and `conduit(id)` return scoped endpoints. `push(&mut ConduitBatch)` transfers slabs for the consumed prefix and waits on readiness for the suffix. `read(session_id, capacity)` returns owned payloads, where session ID zero selects round robin. `close()` reports undelivered lossless records. Send and receive obey the configured direction. |
| `tools::Tools<T>` | Implements Tool revision 2 for a `Tool` returning runtime footprints and `ToolOutput { bytes, opaque, notices }`. It acknowledges a batch, executes with each item's authority, and publishes a terminal record per item. Work must respect the context's cancellation token. |
| `reducer::Reducers<R>` | Implements `Init`, `Apply`, `Read`, and `Release` with immutable leases and `Fold { state, tool_output_overrides }`. A clean fold keeps the base lease. The generated `StateHandle.retained_bytes` maps to protojson `residentBytes`. |
| Domain and assets | Use `SessionId`, `ModelRef`, `Message`, `Event`, `Envelope`, `Projection`, and `bundle::{Bundle, PreparedAgent, PreparedResource}` for pure Rust values. The `conversion` module maps typed wire messages and attachments to domain values. For complete assets request `manifest` in `CatalogReader.GetBundle` and decode it with `conversion::decode_bundle`. |
| `test_host::TestHost` | Models one bundle generation, including per-session logs, staged receipts, single-use peer event grants, a logical clock, scripted calls, and memory conduits. Use `script` for RPC results supplied by the test scenario. |

The [migration reference](native-v2-to-v3-rust.md) maps ABI v2 authoring
interfaces to their v3 replacements. The [service bindings](native-v3-services.md)
and [conduit reference](native-v3-conduits.md) describe the exact wire behavior.
