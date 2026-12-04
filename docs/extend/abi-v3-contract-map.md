# Native ABI v2 to v3 contract map

This map gives a migration destination for each v2 trait method and each type
in the [ABI v2 usage inventory](abi-v2-inventory.md). The
[Native ABI v3 ADR](../architecture/native-abi-v3.md) defines ownership,
negotiation, scheduling and coexistence. The C signatures and protobuf field
numbers are defined in `crates/hya-native-v3-wire/include/hya_bundle.h` and
`proto/hya/native/v3/`.

## Using the contract

Compile a C11 or C++17 bundle against `hya_bundle.h`. A Rust host or bundle can
use `hya-native-v3-wire` for the C layouts, compiled messages and dispatch
constants. Run `cargo test -p hya-native-v3-wire` to check the C layout and
both encodings. Regenerate the header and Rust bindings with
`cargo run -p xtask -- gen-native` after adding a service or method. See
[Native ABI v3 service bindings](native-v3-services.md) for typed calls,
dispatchers, and descriptor lock checks.

For example, a bundle that read an entire projection to render the latest
20 messages can require `hya.native.v3.host.SessionStore` revision 1. After
negotiation, it sends this `ReadProjectionRequest` using its scoped token and
the generated `HYA_V3_SESSION_STORE_READ_PROJECTION` method ID:

```json
{
  "session": "s_01954fd3-f499-7cb0-9c3f-2c27ddab4e4b",
  "fieldMask": { "paths": ["messages"] },
  "range": { "tail": 20 }
}
```

Keep the request and its attachments valid through the terminal callback.
Read `projection.revision` and `projection.throughSeq` with the returned
messages. A follow-up compare-and-append uses `throughSeq` as its expected
last sequence. A paged reader passes back `nextCursor` with the same query
and scope. Cursors identify a consistent revision and expire when the host
can no longer serve it.

A v3 manifest selects `runtime.abi_version: 3` when the v3 loader ships.
Registry v2 uses `/.well-known/hya-registry-v2.json` and `/v2/**`. Registry
v1 (`/v1/**`) is deprecated and serves byte-compatible v2 artifacts during
the overlap. See the [cutover schedule](../architecture/native-abi-v3.md#26-coexistence-and-cutover).

## Dispatch and payloads

`hya_v3_entry` exchanges sized tables. The host calls `Handshake.Describe`
and `Handshake.Negotiate` in `bootstrap_encoding` before using the agreed
interfaces and encoding. Interface names in negotiation are the fully
qualified protobuf service names. Every service and method has a nonzero
custom option, `hya.native.v3.interface_id` or `hya.native.v3.method_id`.
The initial revision of each interface is 1. A method ID is local to its
interface. IDs and field numbers remain assigned across revisions.
`gen-native` compiles the descriptor set with vendored `protoc` and emits the
Rust and C dispatch bindings. `check-native` checks their freshness.

| Package below `hya.native.v3` | File | Contract |
| --- | --- | --- |
| Base package | `contract.proto`, `event.proto` | Dispatch options, shared DTOs, presence-aware attachment references and replay events |
| `handshake` | `handshake.proto` | Bootstrap, revisions, named registrations, conduit grants and deprecation |
| `host` | `host.proto` | Session, storage, turn, model, event, catalog, extension, deadline, job, busy lease, governor, tool and rewrite operations |
| `bundle` | `bundle.proto` | Service lifecycle, typed intercepts, drivers, API/URI, admission, reducers, tools, rewriters and post-write |
| `stream` | `stream.proto` | Live, durable, transient and observer conduit records and post-commit receipts |
| `provider` | `provider.proto` | Segmented encode, per-read SSE decode and compact, catalog and OAuth |

A message field of type `AttachmentRef` selects a zero-based attachment
index from its call, callback or conduit record. Presence of the message
distinguishes a reference to slot zero from absence. JSON attachments
preserve the original UTF-8 bytes, including numbers of arbitrary
precision. Text and opaque payloads carry their own media tags. OS paths in
the schema use raw `bytes`, base64-encoded in protojson. Canonical protojson
represents 64-bit integers as decimal strings and readers ignore unknown
fields. Older protojson readers reject unknown enum names in existing
fields, so existing enums cannot gain variants. Define a new enum with a
new field or method when the vocabulary needs to grow. The C status uses
gRPC numbering. Optional `ErrorDetail` supplies
the original error domain and reason, including a stale-fence reason on a
precondition failure and a sequence conflict reason on an aborted append.
The reducer's resident-memory metric uses the source field
`StateHandle.retained_bytes` and the protojson key `residentBytes`.

Conduit buffers are bounded in bytes. For lossless delivery, preserve the
unaccepted input suffix and resume it after a writable edge. Slab ownership
transfers only for the accepted prefix. The reader releases slab IDs passed
by a drain, and copies borrowed slices before the next drain or close.
A droppable stream's lag record carries the dropped count and resync
watermark. For retained data larger than the record budget, use a slab
reference and account its backing bytes against the host slab budget.

## Trait methods

Service and message names below omit the `hya.native.v3` prefix. The 63
methods in the seven `HostRuntime` planes have 50 active wire operations.
The 13 deferred rows were unused in production at the inventory pin. Seven
getters resolve negotiated interfaces and `TurnAdmission::admit` makes the
71st method. The three defining crates declare 33 public traits at the pin.
The linked `hya_native_v3_wire::domain` reducer is included as the 34th contract, and the
local tokenizer seam is listed for reference.
### HostRuntime and admission

| ABI v2 method | ABI v3 contract |
| --- | --- |
| `HostSessionStore::session_exists` | `host.SessionStore.SessionExists` |
| `HostSessionStore::read_events` | `host.SessionStore.ReadEvents` |
| `HostSessionStore::append_events` | `host.SessionStore.AppendEvents` |
| `HostSessionStore::append_extension_event` | `host.SessionStore.AppendExtensionEvent` |
| `HostSessionStore::read_projection` | `host.SessionStore.ReadProjection`. Mask and range at a single revision. |
| `HostSessionStore::read_extension_state` | `host.SessionStore.ReadExtensionState` |
| `HostSessionStore::session_metadata` | `host.SessionStore.SessionMetadata` |
| `HostSessionStore::list_sessions` | Deferred |
| `HostSessionStore::runtime_owner_id` | `host.SessionStore.RuntimeOwnerId` |
| `HostSessionStore::find_sessions_with_extension` | `host.SessionStore.FindSessionsWithExtension` |
| `HostSessionStore::stage_extension_event` | `host.SessionStore.StageExtensionEvent`. Per-call staging token; `bundle.CommitObserver.Committed` delivers the receipt after the result transaction commits. |
| `HostSessionStore::append_batch` | `host.SessionStore.AppendBatch`. Expected sequences, session fence, claim mutations and prepared-event capabilities in one write. |
| `HostSessionStore::project_changes` | `host.SessionStore.ProjectChanges` |
| `HostSessionStore::allowed_workspace_roots` | `host.SessionStore.AllowedWorkspaceRoots` |
| `HostBundleStorage::get_transient_state` | `host.BundleStorage.GetTransientState` |
| `HostBundleStorage::set_transient_state` | `host.BundleStorage.SetTransientState` |
| `HostBundleStorage::subscribe_transient_state` | `host.BundleStorage.SubscribeTransientState`. Conflatable snapshot and updates over a credited stream. |
| `HostBundleStorage::get_state` | `host.BundleStorage.GetState` |
| `HostBundleStorage::put_state` | `host.BundleStorage.PutState` |
| `HostBundleStorage::delete_state` | Deferred |
| `HostBundleStorage::list_state` | Deferred |
| `HostBundleStorage::acquire_claim` | `host.BundleStorage.AcquireClaim` |
| `HostBundleStorage::renew_claim` | `host.BundleStorage.RenewClaim` |
| `HostBundleStorage::release_claim` | `host.BundleStorage.ReleaseClaim` |
| `HostBundleStorage::read_claim` | `host.BundleStorage.ReadClaim` |
| `HostBundleStorage::list_claims` | `host.BundleStorage.ListClaims` |
| `HostTurnRunner::spawn_session` | Deferred |
| `HostTurnRunner::list_child_sessions` | Deferred |
| `HostTurnRunner::run_turn` | `host.TurnRunner.RunTurn` |
| `HostTurnRunner::run_turn_with_admission` | `host.TurnRunner.RunTurnWithAdmission`. Invoke the granted admission handle after fenced readiness under the turn lease. |
| `HostTurnRunner::stop_fenced_sidecar` | `host.TurnRunner.StopFencedSidecar` |
| `HostTurnRunner::spawn_session_and_run` | `host.TurnRunner.SpawnSessionAndRun` |
| `HostTurnRunner::steer_turn` | Deferred |
| `HostTurnRunner::cancel_turn` | `host.TurnRunner.CancelTurn` |
| `HostTurnRunner::turn_status` | `host.TurnRunner.TurnStatus` |
| `HostTurnRunner::user_text` | `host.TurnRunner.UserText` |
| `HostTurnRunner::drain_cause` | `host.TurnRunner.DrainCause` |
| `HostModelCaller::complete` | `host.ModelCaller.Complete` |
| `HostModelCaller::stream` | `host.ModelCaller.Stream`. Read credited model chunks with terminal reason or error. |
| `HostModelCaller::compact_window` | `host.ModelCaller.CompactWindow` |
| `HostModelCaller::model_window` | Deferred |
| `HostModelCaller::resolve_model_route` | `host.ModelCaller.ResolveModelRoute` |
| `HostModelCaller::model_catalog` | `host.ModelCaller.ModelCatalog` |
| `HostEventBus::publish` | Deferred |
| `HostEventBus::subscribe` | `host.EventBus.Subscribe`. Register a bounded, filtered event subscription. |
| `HostEventBus::publish_extension` | `host.EventBus.PublishExtension` |
| `HostCatalogReader::list_agents` | Deferred |
| `HostCatalogReader::get_agent` | `host.CatalogReader.GetAgent` |
| `HostCatalogReader::list_skills` | Deferred |
| `HostCatalogReader::list_bundles` | Deferred |
| `HostCatalogReader::get_bundle` | `host.CatalogReader.GetBundle` |
| `HostCatalogReader::bundle_config` | `host.CatalogReader.BundleConfig` |
| `HostCatalogReader::global_config` | `host.CatalogReader.GlobalConfig` |
| `HostCatalogReader::resolve_scope_catalog` | `host.CatalogReader.ResolveScopeCatalog` |
| `HostCatalogReader::agent_call_options` | `host.CatalogReader.AgentCallOptions` |
| `HostCatalogReader::authorize_agent_run` | `host.CatalogReader.AuthorizeAgentRun` |
| `HostCatalogReader::authorize_permission` | `host.CatalogReader.AuthorizePermission` |
| `HostExtensionRegistry::list_extensions` | Deferred |
| `HostExtensionRegistry::has_bundle` | `host.ExtensionRegistry.HasBundle` |
| `HostExtensionRegistry::invoke_bundle_api` | `host.ExtensionRegistry.InvokeBundleApi`. A successful reply can carry single-use prepared-event capabilities. |
| `HostExtensionRegistry::invoke_tool` | Deferred |
| `HostExtensionRegistry::has_hook` | `host.ExtensionRegistry.HasHook` |
| `HostExtensionRegistry::invoke_hook` | `host.ExtensionRegistry.InvokeHook` |
| `HostRuntime::session_store` | Negotiated `host.SessionStore` interface. |
| `HostRuntime::bundle_storage` | Negotiated `host.BundleStorage` interface. |
| `HostRuntime::turn_runner` | Negotiated `host.TurnRunner` interface. |
| `HostRuntime::model_caller` | Negotiated `host.ModelCaller` interface. |
| `HostRuntime::event_bus` | Negotiated `host.EventBus` interface. |
| `HostRuntime::catalog_reader` | Negotiated `host.CatalogReader` interface. |
| `HostRuntime::extension_registry` | Negotiated `host.ExtensionRegistry` interface. |
| `TurnAdmission::admit` | `bundle.Admission.Admit`. Absent message ID skips the round. |

### Lifecycle, hooks, drivers, routing and reducers

| ABI v2 method | ABI v3 contract |
| --- | --- |
| `NativeService::id` | `handshake.Export.name` |
| `NativeService::start` | `bundle.Service.Start`. Scoped calls use negotiated interfaces. |
| `NativeService::stop` | `bundle.Service.Stop`, including drain cause and terminal drain completion. |
| `NativeService::health` | `bundle.Service.Health` |
| `NativeService::is_session_busy` | `host.BusyLeases.Acquire` / `Release` publish busy transitions. |
| `NativeService::cancel_session` | `bundle.Service.CancelSession` |
| `NativeService::wait_session_idle` | `bundle.Service.WaitSessionIdle` |
| `NativeHook::id` | `handshake.Export.name` |
| `NativeHook::hook_points` | `bundle.HookRegistration.interests` |
| `NativeHook::tool_execute_before` | `Hook.Intercept` with `ToolBeforeInput` and a continue, rewrite, veto, or turn grant. |
| `NativeHook::tool_execute_after` | `Hook.Intercept` with `ToolAfterInput` and a staging token. The reply can replace the tool result. |
| `NativeHook::tool_visibility` | `Hook.Intercept` with candidate tools, session binding and depth. The reply preserves, hides or allows only named tools. |
| `NativeHook::compaction_before` | `Hook.Intercept` with `CompactionInput` and an optional skip or replacement. |
| `NativeHook::compaction_after` | Batched `stream.HookObservation` records. |
| `NativeHook::session_start` | Batched `stream.HookObservation` records. |
| `NativeHook::session_end` | Batched `stream.HookObservation` records. |
| `NativeHook::command_execute_before` | `Hook.Intercept` with `CommandInput`, returning rewritten text or a declarative `ExecuteUserTool` outcome for an authentic shell request. |
| `NativeHook::message_user_before` | `Hook.Intercept` with `user_text`, returning rewritten text. |
| `NativeHook::turn_admit` | `Hook.Intercept` with `TurnAdmitInput`. Deferred readiness uses `Hook.AwaitReadiness`. |
| `NativeHook::text_complete` | `Hook.Intercept` with `TextCompleteInput` and optional replacement text. |
| `NativeHook::chat_params` | `Hook.Intercept` with `ChatParamsInput` and a JSON attachment. |
| `NativeHook::model_fallback` | `Hook.Intercept` with `ModelFallbackInput` and an optional replacement model. |
| `NativeHook::permission_ask` | `Hook.Intercept` with the action and resource. Absent outcome defers; a decision preserves once, always or rejection with feedback. |
| `NativeHook::permission_approve` | `Hook.Intercept` with `PermissionApproveInput` and an optional scoped decision. |
| `NativeHook::declared_points` | `bundle.HookRegistration.declared_points` |
| `NativeHook::invoke_declared` | `Hook.InvokeDeclared`. Absent output defers to the next implementer. |
| `NativeHook::is_healthy` | `Service.Health`. |
| `NativeHook::permission_identity` | `bundle.HookRegistration.permission_identity` |
| `NativeHook::on_event` | Batched `stream.HookObservation` over a filtered conduit. |
| `NativeHook::model_stream_permit` | R4. `host.StreamGovernor.Configure` sets depth tiers. The host admits and releases per-stream capacity locally. |
| `NativeHook::turn_stop` | `Hook.Intercept` with the finish cause. The reply reports whether the bundle held work. |
| `NativeHook::session_close` | `Hook.Intercept` close barrier. An error refuses deletion. |
| `NativeHook::headless_run` | `Hook.Intercept` with headless phase and optional finish reason, returning a pending line. |
| `NativeHook::session_restore` | `Hook.Intercept` restore barrier, returning an optional prompt addition. |
| `NativeHook::runtime_restored` | `Hook.Intercept` lifecycle barrier, after all restore prompts are admitted. |
| `NativeDriver::name` | `handshake.Export.name` |
| `NativeDriver::run` | `bundle.Driver.Run`, with call cancellation, scoped authority, output and exit code. |
| `NativeBundleApiHandler::id` | `handshake.Export.name` |
| `NativeBundleApiHandler::endpoints` | `bundle.ApiRegistration.endpoints` |
| `NativeBundleApiHandler::handle` | `bundle.BundleApi.Handle`, with routed scope, path parameters and byte body. |
| `UriSchemaHandler::scheme` | `bundle.UriRegistration.scheme` |
| `UriSchemaHandler::description` | `bundle.UriRegistration.description` |
| `UriSchemaHandler::writable` | `bundle.UriRegistration.writable` |
| `UriSchemaHandler::read` | `bundle.UriHandler.Read` |
| `UriSchemaHandler::write` | `bundle.UriHandler.Write` |
| `ProjectionReducer::bundle_id` | `bundle.ReducerRegistration.owner_bundle` |
| `ProjectionReducer::schema_version` | `bundle.ReducerRegistration.schema_version` |
| `ProjectionReducer::initial_state` | `bundle.Reducer.Init` |
| `ProjectionReducer::apply` | `bundle.Reducer.Apply` on an immutable prior generation. `Read` is masked; `Release` retires a generation. |
| `ProjectionReducer::tool_output_overrides` | `bundle.ApplyResponse.tool_output_overrides`, applied before the next model request. |
| `ProjectionReducer::observed_bundles` | `bundle.ReducerRegistration.observed_bundles` |
| `IntoRegistrationResult::into_registration_result` | SDK-local registration conversion. Entry and terminal completion use C status codes. |

### Tool and rewrite planes

| ABI v2 method | ABI v3 contract |
| --- | --- |
| `Tool::name` | `bundle.ToolRegistration.schema.name` |
| `Tool::schema` | `bundle.ToolRegistration.schema`, identifies the tool. The prepared manifest descriptor supplies the input schema. |
| `Tool::result_policy` | `bundle.ToolRegistration.result_policy` |
| `Tool::ends_turn` | `bundle.ToolRegistration.ends_turn` |
| `Tool::notices` | `ToolResult.notices`, with registration-level policy and per-result restriction. |
| `Tool::execute` | `bundle.Tool.SubmitBatch`, per-item scoped context, batched effects and operation-correlated completions. `CancelBatch` cancels selected calls in the [conduit protocol](native-v3-tools.md). |
| `NestedTools::list` | `host.ToolHost.ListNested` |
| `NestedTools::call` | `host.ToolHost.CallNested` or the nested-call batch effect. |
| `NestedTools::workspace_state` | `host.ToolHost.WorkspaceState` |
| `NestedTools::run_agent` | `host.ToolHost.RunAgent` |
| `PermissionInterceptor::semantic_identity_v1` | `bundle.HookRegistration.permission_identity` when exported. The host composes the resulting identity into saved-grant matching. |
| `PermissionInterceptor::intercept` | `bundle.Hook.Intercept` at `PERMISSION_ASK`; host-only rules continue to run locally. |
| `PostWriteNormalizer::normalize` | `bundle.PostWrite.Normalize`, invoked from the PostWrite effect under the originating reservation. |
| `DynamicUriHandler::scheme` | `bundle.UriRegistration.scheme` for custom schemes; builtin adapter remains local. |
| `DynamicUriHandler::writable` | `bundle.UriRegistration.writable` for custom schemes; builtin adapter remains local. |
| `DynamicUriHandler::read` | `bundle.UriHandler.Read` for custom handlers; use the scoped URI-read effect from a tool. |
| `DynamicUriHandler::write` | `bundle.UriHandler.Write` for custom handlers; use the scoped URI-write effect from a tool. |
| `ExtensionPlane::into_stored` | Replaced by `bundle.ToolCallContext` lineage/roster data and host reservation capability. |
| `ExtensionPlane::from_stored` | Use `host.ToolHost.ReadContext` for ParentSession and AgentRoster or send the scoped PostWrite effect. |
| `SessionLog::projection` | `host.RewriteHost.Measure` and `ReadTranscript` expose scoped sizes and messages. |
| `SessionLog::append` | `host.RewriteHost.Append` and `Complete` stage a batch under the active rewrite token. |
| `Transcript::messages` | `host.RewriteHost.ReadTranscript` at a returned projection revision. |
| `ModelHost::compact_window` | `host.RewriteHost.CompactWindow` uses the rewrite scope and bound route. |
| `CompactionHooks::before` | `host.RewriteHost.BeforeCompaction` |
| `CompactionHooks::after` | `host.RewriteHost.AfterCompaction` |
| `Rewriter::before_round` | `bundle.Rewriter.BeforeRound` |
| `Rewriter::rewrite_now` | `bundle.Rewriter.RewriteNow` |

### Provider and OAuth planes

| ABI v2 method | ABI v3 contract |
| --- | --- |
| `Protocol::kind` | `provider.ProtocolRegistration.kind` |
| `Protocol::aliases` | `provider.ProtocolRegistration.aliases` |
| `Protocol::description` | `provider.ProtocolRegistration.description` |
| `Protocol::endpoint_url` | `EncodedRequest.url` from `Protocol.Encode`. |
| `Protocol::auth_headers` | `EncodedRequest.auth_headers` binds a scoped credential token to each header. |
| `Protocol::gateway_auth_headers` | `RequestAuthority.gateway_partition` selects the gateway header policy. Host restricts the authority issued for that partition. |
| `Protocol::compaction` | `ProtocolRegistration.compact` and `Protocol.CompactRequest` / `CompactReply`. |
| `Protocol::min_output_tokens` | `ProtocolRegistration.min_output_tokens` |
| `Protocol::models_url` | `Protocol.CatalogRequest` with base URL. |
| `Protocol::models_page_url` | `Protocol.CatalogRequest` with endpoint and cursor. |
| `Protocol::models_next_cursor` | `CatalogParseResponse.next_cursor` |
| `Protocol::parse_models` | `Protocol.CatalogParse` |
| `Protocol::supports_prompt_cache` | `ProtocolRegistration.prompt_cache` |
| `Protocol::encode_with_compat` | `Protocol.Encode` with compatibility attachment and model constraints. |
| `Protocol::post_encode` | Fold final headers and body changes into the `Protocol.Encode` reply. |
| `Protocol::supports_tool_images` | `ProtocolRegistration.tool_images` |
| `Protocol::reasoning_replay_policy` | `ProtocolRegistration.reasoning_replay` |
| `Protocol::reasoning_variant_labels` | `ProtocolRegistration.reasoning_variant_labels` |
| `Protocol::encode` | `Protocol.Encode` with request segments. |
| `Protocol::encode_for_model` | `Protocol.Encode` with output limit and image capability. |
| `Protocol::decoder` | `Protocol.OpenDecoder` and `ReleaseDecoder` bound state to the upstream stream. |
| `Decoder::push` | `provider.Protocol.DecodeRead` handles all host-framed SSE from one upstream read. |
| `Decoder::finish` | `provider.Protocol.DecodeRead` with `eof = true` flushes remaining records before release. |
| `CompactWire::endpoint` | `provider.Protocol.CompactRequest` returns the upstream URL. |
| `CompactWire::encode` | `provider.Protocol.CompactRequest` returns the encoded body and headers. |
| `CompactWire::parse` | `provider.Protocol.CompactReply` returns the opaque marker attachment. |
| `Provider::id` | Host-local configured route ID. |
| `Provider::capabilities` | Host-local route capability resolution, using `provider.ModelCapabilities` from discovery. |
| `Provider::reasoning_default` | Host-local per-model default, using discovered `reasoning_default` when configured. |
| `Provider::reasoning_replay_policy` | Host-local route policy derives from `provider.ProtocolRegistration.reasoning_replay`. |
| `Provider::sends_tool_images` | Host-local capability calculation from model metadata and registration. |
| `Provider::supports_reasoning_effort` | Host-local route validation from configured or discovered labels. |
| `Provider::catalog` | Host-local aggregation from configured routes and `provider.Protocol.CatalogParse`. |
| `Provider::stream` | Host-local transport, `provider.Protocol.Encode` and `DecodeRead` at the codec boundary. |
| `Provider::compact_responses` | Host-local transport with `provider.Protocol.CompactRequest` and `CompactReply` codec operations. |
| `OAuthHttpClient::post_form` | `provider.OAuthHost.Post` with form fields and scoped secret substitutions. |
| `OAuthHttpClient::post_json` | `provider.OAuthHost.Post` with a JSON attachment. |
| `ProviderAuthFlow::oauth_type` | `provider.OAuthRegistration.oauth_type` |
| `ProviderAuthFlow::default_base_url` | `provider.OAuthRegistration.default_base_url` |
| `ProviderAuthFlow::default_model` | `provider.OAuthRegistration.default_model` |
| `ProviderAuthFlow::supports_loopback` | `provider.OAuthRegistration.supports_loopback` |
| `ProviderAuthFlow::login` | `provider.OAuth.Start` with login, then `Advance` with host-managed browser and polling state. |
| `ProviderAuthFlow::refresh` | `provider.OAuth.Start` with refresh and a scoped credential token, then `Advance` as needed. |

### Linked projection and tokenizer traits

| ABI v2 method | ABI v3 contract |
| --- | --- |
| `hya_native_v3_wire::domain::ProjectionReducer::bundle_id` | Local fold adapter identity corresponds to `bundle.ReducerRegistration.owner_bundle`. |
| `hya_native_v3_wire::domain::ProjectionReducer::version` | Local fold version corresponds to `bundle.ReducerRegistration.schema_version`. |
| `hya_native_v3_wire::domain::ProjectionReducer::snapshot_key` | Host derives a cache signature from the owner and observer registrations. |
| `hya_native_v3_wire::domain::ProjectionReducer::fold_extension` | Local and fixture fold logic. Native extensions receive ordered batches in `bundle.Reducer.Apply`. |
| `hya_native_v3_wire::domain::ProjectionReducer::fold_extension_with_meta` | Local and fixture fold logic. The wire batch carries event sequence and time in `Envelope`. |
| `hya_native_v3_wire::domain::Tokenizer::name` | Linked tokenizer diagnostic name. |
| `hya_native_v3_wire::domain::Tokenizer::count_text` | Linked token estimate. Rewriters receive pressure and accounting mode as data. |

## Host type and nested-shape inventory

**Wire** means the value has a typed field, message or raw attachment at the
boundary. **Local** means the helper or domain type stays linked on the side
that uses it. **Replacement** means a scoped service, handle, host-owned
operation or deferred capability takes the place of the v2 Rust type.
Source files identify defining symbols and disambiguate types with the same
name. Counts follow the inventory's static source index.

### `hya_native_v3_wire::domain`

| V2 type | Defining source | Class | V3 representation |
| --- | --- | --- | --- |
| `Action` | `tool_error.rs:12` | Wire | `PermissionAction` in host authorization and tool effects. |
| `ActorClaim` | `ids.rs:309` | Wire | `SessionFence` with actor, owner, holder, epoch and expiry. |
| `ActorEpoch` | `ids.rs:238` | Wire | `SessionFence.epoch` and `ClaimLease.epoch`, uint64. |
| `AgentName` | `model.rs:51` | Wire | String agent identifiers, including `AgentDescriptor.name`. |
| `AgentRole` | `bundle/model.rs:14` | Wire | `host.AgentRole`, main or child. |
| `ApiMethod` | `bundle/api.rs:41` | Wire | `HttpMethod` on API registration and invocation. |
| `ApiScope` | `bundle/api.rs:86` | Wire | `bundle.ApiScope` on endpoint registration and dispatch. |
| `Bundle` | `bundle/model.rs:365` | Wire | Bounded `host.BundleDescriptor` and manifest attachment. |
| `BundleIdentity` | `bundle/model.rs:102` | Wire | `BundleDescriptor` identity fields id, version and publisher. |
| `CompactionStrategy` | `event.rs:697` | Wire | `CompactionStrategy` in `ContextCompacted` records. |
| `Envelope` | `event.rs:793` | Wire | `Envelope` in event reads, appends, reducers and observer records. |
| `Event` | `event.rs:59` | Wire | Typed `Event` variants and raw attachment fields for arbitrary payloads. |
| `EventSeq` | `ids.rs:437` | Wire | Uint64 `Envelope.seq`, range bounds and expected sequence. |
| `FinishCause` | `message.rs:48` | Wire | `FinishCause` in stop, drain and message terminal records. |
| `FinishReason` | `message.rs:27` | Wire | `FinishReason` in turns, messages and terminal model chunks. |
| `HandoffPolicy` | `bundle/model.rs:63` | Wire | `host.HandoffPolicy` on prepared agent metadata. |
| `MemberId` | `ids.rs:356` | Local | Bundle-domain identifier owned by the bundle and its fixtures. |
| `Message` | `message.rs:275` | Wire | `Message` in model, transcript and projected message views. |
| `MessageId` | `ids.rs:191` | Wire | String message ID in tool, event, transcript and admission messages. |
| `MessageProjection` | `projection/session.rs:113` | Wire | `host.ProjectedMessage` within bounded projection reads. |
| `ModelPolicy` | `bundle/model.rs:114` | Wire | `host.AgentModelPolicy` in the agent descriptor. |
| `ModelRef` | `model.rs:55` | Wire | `ModelRef` with provider, model and optional reasoning. |
| `OperationId` | `ids.rs:325` | Wire | `ToolBatchItem.operation_id` and `ToolCompletion.operation_id`, retaining the durable UUID identity. |
| `OwnerRunId` | `ids.rs:272` | Wire | String owner run ID in `RuntimeOwnerIdResponse` and `SessionFence`. |
| `Part` | `message.rs:224` | Wire | `MessagePart` content in provider and transcript messages. |
| `PartId` | `ids.rs:193` | Wire | String part ID on event, stream and message records. |
| `PartProjection` | `projection/session.rs:199` | Wire | `MessagePart` in the projected message, including eviction notice on tool parts. |
| `PreparedAgent` | `bundle/model.rs:143` | Wire | `host.AgentDescriptor` scoped catalog data. |
| `PreparedResource` | `bundle/model.rs:183` | Wire | Resource metadata selected from `BundleDescriptor.manifest`; resource content remains a bulk attachment when needed. |
| `ProjectChanges` | `project.rs:8` | Wire | `host.ProjectChangesRequest` and `ProjectChangesResponse` with bounded results. |
| `ProjectFileChange` | `project.rs:26` | Wire | `host.ProjectFileChange` with raw path, session and latest change time. |
| `ProjectId` | `ids.rs:362` | Wire | String project identifiers on session and project requests. |
| `Projection` | `projection/mod.rs:45` | Replacement | Host-owned state exposed through bounded `SessionStore.ReadProjection`; reducer state uses `StateHandle` generations. |
| `ProjectionReducer` | `projection/extension.rs:15` | Local | Linked fold adapter and test helper. Native reducers use `bundle.Reducer`. |
| `ProjectionReducerRegistry` | `projection/extension.rs:67` | Local | Linked local fold registry and fixture support. |
| `ProjectSessionChange` | `project.rs:17` | Wire | `host.ProjectSessionChange` with latest update time. |
| `ReasoningReplayPolicy` | `context.rs:119` | Wire | `ReasoningReplay` in provider metadata and rewrite context. |
| `Resource` | `tool_error.rs:110` | Wire | `PermissionResource` with generic kind and optional path bytes. |
| `ResourceView` | `bundle/model.rs:126` | Wire | `host.ResourceView` on agent descriptors. |
| `Role` | `message.rs:12` | Wire | `MessageRole` in transcript and event messages. |
| `SessionId` | `ids.rs:62` | Wire | String session identity on scoped requests, events and replies. |
| `SessionKind` | `event.rs:24` | Wire | `SessionKind` in session creation and projection views. |
| `SessionProjection` | `projection/session.rs:20` | Wire | Bounded `host.ProjectionView`, including selected session and message fields. |
| `TokenAccounting` | `context_tokens.rs:219` | Local | Linked accounting and tokenizer math. The host supplies pressure in the rewrite request. |
| `TokenAccountingMode` | `tokens.rs:8` | Wire | `bundle.TokenAccounting` in `RewriteContext`. |
| `TokenCount` | `context_tokens.rs:202` | Local | Linked accounting and tokenizer math. The host supplies pressure in the rewrite request. |
| `TokenSource` | `tokens.rs:47` | Wire | Bundle-owned context status in an extension JSON attachment. |
| `TokenUsage` | `message.rs:95` | Wire | `TokenUsage` on model and message completion and usage records. |
| `ToolCallId` | `ids.rs:198` | Wire | String call ID in tool invocations, results and events. |
| `ToolError` | `tool_error.rs:169` | Wire | C status and `ErrorDetail`, or `OperationError` in a per-item `ToolResult`. |
| `ToolImages` | `context.rs:275`` | Local | Linked provider media conversion helpers over message parts and attachment bytes. |
| `ToolName` | `model.rs:59` | Wire | String tool name in tool schemas, invocations and events. |
| `ToolPartState` | `message.rs:186` | Wire | `ToolPartState` on a tool part or state-change event. |
| `ToolSchema` | `model.rs:65` | Wire | `ToolSchema` with input/output schema attachments. |
| `UsagePurpose` | `message.rs:170` | Wire | `UsagePurpose` for model calls and usage attribution. |

### `hya-provider`

| V2 type | Defining source | Class | V3 representation |
| --- | --- | --- | --- |
| `Capabilities` | `lib.rs:228` | Wire | `provider.ModelCapabilities` in discovery results; host composes route capabilities. |
| `CatalogDiscoveryRequest` | `catalog_discovery.rs:44` | Local | Host constructs upstream discovery transport requests from codec output. |
| `CatalogFailure` | `catalog_discovery.rs:319` | Wire | Provider status and `ErrorDetail`; record stream errors can carry the same domain and reason. |
| `CompactedWindow` | `lib.rs:462` | Wire | Opaque compact marker attachment from `provider.Protocol.CompactReply`. |
| `CompactWire` | `lib.rs:604` | Replacement | `provider.Protocol` or `provider.OAuth` dispatch replaces Rust codec and auth objects. |
| `CompletionRequest` | `lib.rs:441` | Wire | `provider.EncodeInput` and ordered `EncodeSegment` updates. |
| `Decoder` | `lib.rs:794` | Replacement | `provider.Protocol` or `provider.OAuth` dispatch replaces Rust codec and auth objects. |
| `DiscoveredModel` | `catalog_discovery.rs:85` | Wire | `provider.ModelDescriptor` from `Protocol.CatalogParse`. |
| `EventStream` | `lib.rs:117` | Replacement | Per-read decode flow and bounded conduit batches; transport stays host-owned. |
| `HttpProvider` | `http.rs:168` | Local | Host-local transport, route merge and registry implementation. |
| `ImageData` | `media.rs:28` | Local | Linked provider media conversion helpers over message parts and attachment bytes. |
| `ModelLimitOverride` | `http.rs:183` | Local | Host-local transport, route merge and registry implementation. |
| `OAuthCredential` | `oauth.rs:25` | Replacement | Host-owned credential store with scoped tokens and an `OAuthCredentialReceipt`. |
| `OAuthError` | `oauth.rs:55` | Wire | OAuth status and `ErrorDetail`. |
| `OAuthHttpClient` | `oauth.rs:137` | Replacement | `provider.OAuthHost.Post` with scoped request capability. |
| `OAuthHttpResponse` | `oauth.rs:125` | Wire | `provider.PostResponse` with status, public body and scoped secret tokens. |
| `OAuthKind` | `kinds.rs:47` | Local | Local OAuth kind registry keyed by the registered flow name. |
| `OAuthLoginRequest` | `oauth.rs:233` | Wire | `provider.StartRequest` and host-driven `AdvanceRequest`. |
| `OpenAiChatProtocol` | `openai.rs:16` | Local | Linked provider codec implementation or fixture. |
| `Protocol` | `lib.rs:627` | Replacement | `provider.Protocol` or `provider.OAuth` dispatch replaces Rust codec and auth objects. |
| `Provider` | `lib.rs:475` | Local | Host-local configured route trait. The codec methods use `provider.Protocol`. |
| `ProviderAuthFlow` | `oauth.rs:245` | Replacement | `provider.Protocol` or `provider.OAuth` dispatch replaces Rust codec and auth objects. |
| `ProviderCatalogSnapshot` | `catalog.rs:132` | Local | Host-local transport, route merge and registry implementation. |
| `ProviderError` | `lib.rs:121` | Wire | Provider status and `ErrorDetail`; record stream errors can carry the same domain and reason. |
| `ProviderKindEntry` | `kinds.rs:16` | Replacement | `handshake.Registration` protocol and OAuth descriptors and handles. |
| `ProviderKinds` | `kinds.rs:39` | Local | Host-local transport, route merge and registry implementation. |
| `ProviderRouter` | `router.rs:14` | Local | Host-local transport, route merge and registry implementation. |
| `ReasoningEffort` | `lib.rs:289` | Wire | Optional canonical effort label on provider and model requests. |
| `RequestHeader` | `lib.rs:571` | Wire | `provider.Header` and `HeaderBinding`; secret values are resolved by the host. |
| `RequestPurpose` | `lib.rs:562` | Wire | `provider.RequestPurpose` on request authority. |
| `RouteCredential` | `lib.rs:536` | Replacement | `provider.RequestAuthority` and `HeaderBinding`. |
| `RowShape` | `catalog_discovery.rs:175` | Local | Linked provider catalog and call-assembly helpers. |
| `ToolAsm` | `wire.rs:103` | Local | Linked provider catalog and call-assembly helpers. |
| `ToolResult` | `wire.rs:21` | Local | Linked provider wire helper for translating normalized tool messages into upstream JSON. |

### `hya-runtime-abi`

| V2 type | Defining source | Class | V3 representation |
| --- | --- | --- | --- |
| `AgentCallOptions` | `host.rs:890` | Wire | `host.AgentCallOptionsResponse`. |
| `AppendBatch` | `host.rs:73` | Wire | `host.AppendBatchRequest` with fences, preconditions and event capability references. |
| `AppendedBatch` | `host.rs:88` | Wire | `host.AppendBatchResponse` with committed envelopes and acquired leases. |
| `BundleApiInvocation` | `host.rs:1029` | Wire | `BundleApiCall` with body attachment. |
| `BundleApiResult` | `host.rs:1046` | Wire | `BundleApiResult` with HTTP status and body attachment. |
| `BundleCatalogSummary` | `host.rs:862` | Wire | `host.BundleDescriptor` with scoped field selection. |
| `BundleClaimLease` | `host.rs:265` | Wire | `host.ClaimLease` for read, renew, release and batches. |
| `BundleClaimRequest` | `host.rs:250` | Wire | `host.ClaimRequest` for acquire and batches. |
| `BundleStateEntry` | `host.rs:233` | Wire | `host.StateEntry` with CAS version and JSON attachment. |
| `DriverReport` | `extensions.rs:1108` | Wire | `bundle.RunResponse` with output and exit status. |
| `DriverRequest` | `extensions.rs:1093` | Wire | `bundle.RunRequest` with raw workdir and args attachment. |
| `DriverRunOutcome` | `extensions.rs:1120` | Local | Driver-local policy outcome. The portable return is `bundle.RunResponse`. |
| `ExtensionEntry` | `host.rs:1016` | Replacement | Negotiated registration descriptors; the unused host listing operation is deferred. |
| `ExtensionEventContext` | `extensions.rs:872` | Wire | `Envelope` and `EventExtension`, delivered in an ordered reducer batch. |
| `ExtensionKind` | `host.rs:995` | Replacement | Negotiated registration descriptors; the unused host listing operation is deferred. |
| `HeadlessRunPhase` | `extensions.rs:556` | Wire | `bundle.HeadlessInput` phase and finish reason. |
| `HookPoint` | `extensions.rs:103` | Wire | `bundle.HookPoint` in registration and typed intercept requests. |
| `HostBundleStorage` | `host.rs:282` | Replacement | `host.BundleStorage`. |
| `HostCatalogReader` | `host.rs:903` | Replacement | `host.CatalogReader`. |
| `HostError` | `error.rs:12` | Wire | C status and `ErrorDetail`, including stale-fence and sequence-conflict reasons. |
| `HostEventBus` | `host.rs:839` | Replacement | `host.EventBus` and filtered conduits. |
| `HostExtensionRegistry` | `host.rs:1055` | Replacement | `host.ExtensionRegistry`. |
| `HostModelCaller` | `host.rs:788` | Replacement | `host.ModelCaller`. |
| `HostRuntime` | `host.rs:1114` | Replacement | Host C table, negotiated interfaces and call-scoped authority. |
| `HostSessionStore` | `host.rs:97` | Replacement | `host.SessionStore`. |
| `HostTurnRunner` | `host.rs:582` | Replacement | `host.TurnRunner`. |
| `ModelCallRequest` | `host.rs:683` | Wire | `host.ModelCall`. |
| `ModelCallResponse` | `host.rs:717` | Wire | `host.CompleteResponse`. |
| `ModelCatalogEntry` | `host.rs:761` | Wire | `host.ModelCatalogEntry` in paged catalog output. |
| `ModelCatalogSnapshot` | `host.rs:775` | Wire | `host.ModelCatalogResponse` with stable order, routes and continuation. |
| `ModelRouteEntry` | `host.rs:520` | Wire | `host.ModelRouteEntry` with optional reasoning label. |
| `ModelStreamChunk` | `host.rs:735` | Wire | `stream.ModelChunk` conduit record. |
| `ModelToolCall` | `host.rs:706` | Wire | `ToolInvocation` in the model result or conduit. |
| `ModelWindowInfo` | `host.rs:750` | Replacement | Dedicated model-window endpoint is deferred. The host supplies window data in rewrite context. |
| `NativeApiEndpoint` | `extensions.rs:807` | Wire | `bundle.Endpoint` in API registration. |
| `NativeBundleApiHandler` | `extensions.rs:852` | Replacement | `bundle.BundleApi` and endpoint registration. |
| `NativeBundleApiReply` | `extensions.rs:843` | Wire | `BundleApiResult`. |
| `NativeBundleApiRequest` | `extensions.rs:822` | Wire | `bundle.HandleRequest` with mounted scope and path params. |
| `NativeChatParamsInput` | `extensions.rs:456` | Wire | `bundle.ChatParamsInput` and raw JSON params attachment. |
| `NativeCommandBeforeInput` | `extensions.rs:399` | Wire | `bundle.CommandInput`. |
| `NativeCommandBeforeOutcome` | `extensions.rs:413` | Wire | `bundle.CommandOutcome` including declarative user-tool execution. |
| `NativeDriver` | `extensions.rs:1162` | Replacement | `bundle.Driver` dispatch through a registered handle. |
| `NativeHeadlessRunInput` | `extensions.rs:570` | Wire | `bundle.HeadlessInput` under the intercept session. |
| `NativeHook` | `extensions.rs:607` | Replacement | Interest registration, typed intercepts, lifecycle barriers and observer records. |
| `NativeMessageUserBeforeInput` | `extensions.rs:434` | Wire | `bundle.InterceptRequest.user_text` and session. |
| `NativePluginContext` | `abi.rs:94` | Replacement | C table context, handshake metadata and scoped host requests. |
| `NativeRegistrations` | `abi.rs:139` | Replacement | `handshake.DescribeResponse` exports, declarations and registration descriptors. |
| `NativeService` | `extensions.rs:65` | Replacement | `bundle.Service` lifecycle and host busy leases. |
| `NativeSessionCloseInput` | `extensions.rs:548` | Wire | `bundle.InterceptRequest.session_close` scoped to the session. |
| `NativeSessionLifecycleInput` | `extensions.rs:387` | Wire | `stream.SessionLifecycle` observer record for session end. |
| `NativeSessionRestoreInput` | `extensions.rs:579` | Wire | `bundle.InterceptRequest.session_restore` under the session. |
| `NativeStreamPermit` | `extensions.rs:535` | Replacement | R4 host-native acquisition and release, configured by `host.StreamGovernor.Configure`. |
| `NativeStreamPermitInput` | `extensions.rs:524` | Replacement | R4 host-native acquisition and release, configured by `host.StreamGovernor.Configure`. |
| `NativeToolAfterInput` | `extensions.rs:272` | Wire | `bundle.ToolAfterInput` with tool result, notice eligibility and staging token. |
| `NativeToolAfterOutcome` | `extensions.rs:294` | Wire | `bundle.InterceptResponse.tool_after`. |
| `NativeToolResult` | `extensions.rs:255` | Wire | `ToolResult` outcome and structured error. |
| `NativeTurnAdmitInput` | `extensions.rs:511` | Wire | `bundle.TurnAdmitInput` under the intercept session. |
| `NativeTurnAdmitOutcome` | `extensions.rs:585` | Wire | `bundle.TurnAdmitOutcome`, with cancellable readiness handle replacing the local receiver. |
| `NativeTurnStopInput` | `extensions.rs:539` | Wire | `bundle.InterceptRequest.turn_stop` under the intercept session. |
| `ProjectionReducer` | `extensions.rs:898` | Replacement | `bundle.Reducer` control interface with CoW generations and ordered event batches. |
| `ResolvedModelRoute` | `host.rs:538` | Wire | `host.ResolvedModelRoute` with ordered candidates and selected index. |
| `ResolvedModelRouteCandidate` | `host.rs:529` | Wire | `host.ModelRouteEntry` with resolved reasoning. |
| `ScopeCatalogSnapshot` | `host.rs:873` | Wire | `host.ResolveScopeCatalogResponse`, preserving ordered roots and runtime fingerprint. |
| `ServiceHealth` | `extensions.rs:32` | Wire | `bundle.HealthResponse`. |
| `SessionListFilter` | `host.rs:59` | Replacement | Session listing is deferred. Event search and other scoped reads have independent selectors. |
| `SessionSummaryMeta` | `host.rs:34` | Wire | `host.SessionSummary`. |
| `StateEdit` | `state.rs:23` | Local | Linked helper for JSON edits on bundle-managed state. |
| `ToolOutputOverride` | `extensions.rs:890` | Wire | `bundle.ToolOutputOverride` returned with the new generation. |
| `ToolVisibilityInput` | `extensions.rs:304` | Wire | `bundle.ToolVisibilityInput` under the intercept session. |
| `ToolVisibilityOutcome` | `extensions.rs:322` | Wire | `bundle.VisibilityOutcome`. |
| `TurnAdmission` | `host.rs:573` | Replacement | `bundle.Admission.Admit` handle with host turn-lease scope. |
| `TurnOutcome` | `host.rs:456` | Wire | `host.TurnOutcome`. |
| `TurnRouteFailureClass` | `host.rs:491` | Wire | `host.RouteFailureClass`. |
| `TurnRouteOutcome` | `host.rs:555` | Wire | `host.RouteOutcome`. |
| `TurnSpawnRequest` | `host.rs:437` | Wire | `host.SpawnSessionAndRunRequest`; the spawn-only endpoint is deferred. |
| `TurnStart` | `host.rs:425` | Wire | `host.TurnStart`, including atomic if-idle admission. |
| `TurnStartRequest` | `host.rs:395` | Wire | `host.TurnStartInput`. |
| `TurnStatus` | `host.rs:475` | Wire | `host.TurnStatusResponse`, including failure diagnostic. |
| `UriContent` | `extensions.rs:954` | Wire | `bundle.UriReadResponse` and `host.UriContent` tool-effect reply. |
| `UriResolveCtx` | `extensions.rs:941` | Replacement | `bundle.UriContext` plus scoped C authority. |
| `UriSchemaHandler` | `extensions.rs:965` | Replacement | `bundle.UriHandler` and registered URI capability. |

### `hya-tool`

| V2 type | Defining source | Class | V3 representation |
| --- | --- | --- | --- |
| `AgentDef` | `agents.rs:5` | Wire | `bundle.RosterEntry` on each tool context. |
| `ArtifactPlane` | `handle/plane.rs:16` | Replacement | Host-routed URI read/write effects and local adapters. |
| `ArtifactStore` | `handle/artifact.rs:98` | Local | Host or linked artifact implementation behind URI and path operations. |
| `Decision` | `permission.rs:420` | Wire | `PermissionOutcome`, with once, always and reject feedback. |
| `ExtensionPlanes` | `tool.rs:157` | Replacement | Typed lineage and roster data plus reservation-scoped PostWrite effect. |
| `HandleError` | `handle/mod.rs:35` | Wire | URI/tool status or per-effect `ErrorDetail`. |
| `HandleRef` | `handle/reference.rs:167` | Local | Linked handle interpretation, containment and routing helpers; host enforces scope. |
| `HandleRouter` | `handle/router.rs:118` | Replacement | Host-routed URI read/write effects and local adapters. |
| `InteractionPlane` | `interaction.rs:180` | Replacement | `host.ToolEffect.ask` and returned answers. |
| `Mode` | `permission.rs:40` | Local | Linked or host-side permission policy and rule evaluation. |
| `ModelHost` | `rewrite.rs:51` | Replacement | Scoped `host.ModelCaller.CompactWindow`. |
| `ModelWindow` | `rewrite.rs:38` | Wire | `bundle.RewriteContext` window, usage reporting, replay policy and image fields. |
| `Notices` | `tool.rs:397` | Wire | `NoticesPolicy` on registered tools and results. |
| `PermissionInterceptor` | `permission.rs:632` | Replacement | Host rule evaluation or typed permission hook plus registration identity. |
| `PermissionModel` | `permission.rs:52` | Local | Linked or host-side permission policy and rule evaluation. |
| `PermissionPlane` | `permission.rs:688` | Replacement | Call-scoped authorization and batched permission effects. |
| `PermissionRules` | `permission.rs:457` | Local | Linked or host-side permission policy and rule evaluation. |
| `PostWriteNormalizer` | `post_write.rs:32` | Replacement | `bundle.PostWrite.Normalize` invoked through registered handle. |
| `PostWriteOutcome` | `post_write.rs:21` | Wire | `bundle.NormalizeResponse` and `host.PostWriteOutcome`. |
| `PostWritePlane` | `post_write.rs:41` | Replacement | `host.ToolEffect.post_write` under active file reservation. |
| `Pressure` | `rewrite.rs:73` | Wire | `bundle.RewriteContext` pressure counters. |
| `ProjectScope` | `project_scope.rs:24` | Local | Linked handle interpretation, containment and routing helpers; host enforces scope. |
| `QuestionAnswer` | `interaction.rs:84` | Wire | `host.QuestionAnswer` under effect completion. |
| `QuestionInfo` | `interaction.rs:18` | Wire | `host.Question` in `AskQuestions`. |
| `QuestionKind` | `interaction.rs:67` | Wire | `host.Question` in `AskQuestions`. |
| `QuestionOption` | `interaction.rs:9` | Wire | `host.QuestionOption` in each question. |
| `QuestionPrompt` | `interaction.rs:97` | Wire | `host.Question` in `AskQuestions`. |
| `ResolvedHandle` | `handle/router.rs:80` | Local | Linked handle interpretation, containment and routing helpers; host enforces scope. |
| `RewriteCtx` | `rewrite.rs:92` | Replacement | `bundle.RewriteContext` plus scoped transcript, model, log and hook calls. |
| `Rewriter` | `rewrite.rs:128` | Replacement | `bundle.Rewriter` control interface and opaque registration handle. |
| `Rule` | `permission.rs:434` | Local | Linked or host-side permission policy and rule evaluation. |
| `RunDeadline` | `deadline.rs:41` | Replacement | C header monotonic deadline and total budget, plus host stage query. |
| `SchemeRegistry` | `handle/registry.rs:97` | Local | Linked handle interpretation, containment and routing helpers; host enforces scope. |
| `SessionLog` | `rewrite.rs:20` | Replacement | Scoped `SessionStore.ReadProjection` and ordered appends. |
| `SkillCatalogEntry` | `skill.rs:26` | Wire | `host.Skill` on a scoped skill read. |
| `SkillPlane` | `skill.rs:190` | Replacement | Scoped `host.ToolHost.ReadSkill`. |
| `Stage` | `deadline.rs:28` | Replacement | `host.DeadlineStage` from the host stage query. |
| `Tool` | `tool.rs:414` | Replacement | `bundle.Tool` registration, batched execution and cancel. |
| `ToolCtx` | `tool.rs:228` | Replacement | `bundle.ToolCallContext`, per-item authority, staging and scoped effects. |
| `ToolOperation` | `tool.rs:334` | Wire | `bundle.ToolBatchItem` operation ID and call identity, with fence in its context. |
| `ToolRegistry` | `registry.rs:39` | Local | Local registry populated from negotiated registrations. |
| `ToolResultPolicy` | `tool.rs:383` | Wire | `bundle.ToolResultPolicy` in registration. |
| `Transcript` | `rewrite.rs:31` | Replacement | `host.RewriteHost.ReadTranscript` with range, mask and revision. |
| `UriSchemaPlane` | `handle/plane.rs:28` | Replacement | Host-routed URI read/write effects and local adapters. |
| `WriteHandleOutcome` | `handle/router.rs:95` | Local | Linked handle interpretation, containment and routing helpers; host enforces scope. |

### Supplemental nested shapes

| V2 shape | Class | V3 representation |
| --- | --- | --- |
| `BundleToolPlane` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `CliArg` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `CliCommand` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `CliDatabase` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `CliGlobalFlag` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `CliRoutedRefusal` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `CliValue` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `ConfigGeneration` | Wire | Uint64 binding generation in `TurnBindingRecorded` and `ProjectedMessage`. |
| `FileChange` | Wire | `FileChange` in durable file-write events. |
| `FileChangeRecord` | Wire | `host.FileChangeRecord` in bounded message views. |
| `FileRestore` | Wire | `FileRestore` in revert events. File bytes remain host blobs. |
| `FileStamp` | Wire | `FileStamp` with raw path, signed time and optional size. |
| `FileState` | Wire | `FileState` with blob hash and size, absent or omitted state. |
| `MessageError` | Wire | `ErrorDetail` in `ProjectedMessage`. |
| `MessageUsage` | Wire | Attributed usage in `ProjectedMessage.usage` and per-turn usage on `Message`. |
| `ModelCost` | Wire | `provider.ModelCost` in provider discovery capabilities. |
| `PreparedApi` | Wire | `bundle.Endpoint` describes native dispatch; manifest attachment supplies selected manifest metadata. |
| `PreparedCheck` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedJsRuntimeMode` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedNativeArtifact` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedNativeCapability` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedPermissionMode` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedProcessExtension` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedProcessKind` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedRuntime` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedRuntimeKind` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedSchema` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `PreparedTuiExtension` | Wire | Selected prepared manifest metadata in `BundleDescriptor.manifest`; interpretation stays with the manifest reader. |
| `RevertProjection` | Replacement | Host-retained hidden transcript, reconstructed from typed revert events when needed. |
| `SessionUsage` | Wire | `ProjectionView.usage` with model and purpose attribution. |
| `SkillCatalogOrigin` | Wire | `host.SkillOrigin` on a scoped skill read. |
| `StepCut` | Wire | `StepCut` in the typed compaction event. |
| `TodoItem` | Wire | `TodoItem` in todo events and projected todo views. |
| `TodoStatus` | Wire | `TodoStatus` on todo entries. |
| `UsageTotals` | Wire | `host.UsageTotals` with 64-bit counters and attribution. |
| `ViewRef` | Wire | `ViewRef` carries log cut sequence and request identity. |

## Replaced runtime mechanisms

| ABI v2 mechanism | ABI v3 contract |
| --- | --- |
| `hya_native_abi_v2`, `hya_native_register_v2` and Rust-layout identity | Single `hya_v3_entry`, sized C table prefixes, revisioned interfaces and opaque handles. |
| `hya_native_with_runtime_v2` and borrowed Tokio handles | Private executors per side, explicit service drain and terminal-once completion. |
| `hya_native_share_deadline_v2` and shared deadline cell | C call deadlines and `host.DeadlineService.GetWatermarks`. |
| `BackgroundJobs` and destructor-launched work | Host-owned admission, cancellation and draining. Bundle-local tasks are covered by service stop. |
| `ScopedHostRuntime` and foreign-event grants | Scoped C context, `PreparedEventCapability` and atomic expected sequence checks. |
| Session fences and claim holder metadata | `SessionFence`, `ClaimRequest` and `ClaimLease`. The host verifies the recorded holder and actor before renew, release or write. |
| `StagedEventsGuard` and post-commit closures | Tool staging token and `bundle.CommitObserver.Committed` after successful commit. |
| Per-envelope callbacks and async receivers | Filtered, bounded conduits with explicit delivery class, cursor, lag and resync behavior. |
| `NativeStreamPermit` RAII guard | R4 depth-tier configuration and host-local stream admission and release. |
