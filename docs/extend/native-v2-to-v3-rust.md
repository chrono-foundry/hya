# Migrating Rust native bundles from ABI v2 to ABI v3

## Introduction

ABI v3 moves the native boundary to a versioned C function table with typed,
generated messages. Keep the bundle's algorithms and domain model, and update
the code that registers exports, calls the host, and manages live operations.

## Usage

1. Point the bundle to `hya-bundle-sdk` and migrate v2 host-crate imports to the
   SDK's domain modules and generated wire modules.
2. Set `runtime.abi_version: 3` in `bundle.yaml` and keep its declarations in
   sync with `DescribeResponse`. Request a minimum revision for every reverse
   interface used in production. Gate optional methods using
   `CallContext::has_interface`.
3. Migrate registration to `BundleAuthor` and
   `export_native_bundle_v3!(YourBundle, id = "example/your-bundle", version = "1.0.0")`.
4. Move unit host fakes to `test_host::TestHost`. Test multi-bundle engine behavior
   against a real host.

For a worked migration, a v2 service that calls
`host.session_store().session_exists(id).await` declares
`hya.native.v3.host.SessionStore` revision 1 and uses its scoped typed client:

```rust,ignore
use hya_bundle_sdk::{Packet, dispatch::host::session_store, wire::SessionRef};

let exists = context.host()
    .call(session_store::SESSION_EXISTS, Packet::new(SessionRef { session: id.to_string() }))
    .await?
    .message.exists;
```

## Interface definitions

| v2 authoring surface | v3 authoring surface |
| --- | --- |
| `export_native_bundle_v2!`, digest and pinned Rust ABI, `NativePluginContext`, `NativeRegistrations` | `export_native_bundle_v3!`, `Describe` and `Negotiate`, ABI major and table length, interface revisions, registration handles and interest descriptors. |
| Tokio runtime and deadline TLS passed by the host | One SDK-owned runtime per generation. Each `CallContext` exposes cancellation, absolute monotonic deadline, and budget. |
| Seven `HostRuntime` subtraits | Generated host methods for `SessionStore`, `BundleStorage`, `TurnRunner`, `ModelCaller`, `EventBus`, `CatalogReader`, `ExtensionRegistry`, plus `DeadlineService`, `BackgroundJobs`, `BusyLeases`, `StreamGovernor`, `RewriteHost`, `ToolHost`, and `OAuthHost`. |
| `Tool`, `ToolCtx`, dynamic planes | `Tool.Effects`, `SubmitBatch` and `CancelBatch`, with per-item authority, reverse ToolHost effects and a lossless terminal conduit. Put tool output and notices in terminal records. Use `tools::Tools` to manage batch execution. |
| Closure passed to staged extension-event append | `StageExtensionEvent` optionally carries `receipt_id`. Implement `CommitObserver.Committed` to receive it after a successful result transaction. `AppendBatch` consumes exact, single-use grants for foreign extension events from typed peer API offers. |
| `NativeService`, `NativeDriver`, `NativeBundleApiHandler`, `UriSchemaHandler`, `TurnAdmission` | `bundle::{Service, Driver, BundleApi, UriHandler, Admission}` traits. Export capabilities by handles. Use typed reverse busy leases and background jobs for host-owned control. |
| `NativeHook` and per-point v2 arguments | Declare typed observe/intercept interests. Read observation batches from negotiated conduits and handle `Hook.Intercept`, `InvokeDeclared` or `AwaitReadiness` as appropriate. Configure stream admission through `host.StreamGovernor.Configure`. |
| Mutable `ProjectionReducer` | `Reducer.Init/Apply/Read/Release` or `Reducers<R>`. Fold immutable generations, account for retained bytes, return ordered tool output overrides, and retain old leases until release. |
| Provider `Protocol`, streaming HTTP, model catalog, auth flows | `provider.Protocol.Encode` accepts segments and invalidations. `OpenDecoder`, `DecodeRead`, and `ReleaseDecoder` operate on each upstream read and explicit EOF. The host runs I/O and receives decoded records on the granted conduit. Catalog, compact, and OAuth use separate typed RPCs. |
| Tool rewrite plane and post-write hooks | `bundle.Rewriter` with scoped transcript read/measure/spill/append/complete reverse methods. `bundle.PostWrite.Normalize` is invoked under a file reservation. |
| Rust event receiver and app-local host types | Scoped event, model, and transient-state conduits with record-local attachment references and explicit closure. Keep assets and event-log values in SDK pure-data types and convert them at the protocol boundary. |

See the [SDK guide](rust-bundle-sdk.md) for the worked bundle and the
[v3 provider and rewrite reference](native-v3-providers-and-rewrites.md) for
codec state and host I/O contracts.
