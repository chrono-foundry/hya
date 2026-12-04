//! Host-side loading of native v3 bundles.

mod library;
mod minimal_host;
mod tool_descriptors;
mod v3;

#[cfg(unix)]
pub use library::register_native_cache_dir;
pub use minimal_host::{MinimalHostRuntime, noop_host_runtime};
pub use tool_descriptors::tool_effect_selector;
#[cfg(unix)]
pub use v3::conformance;
pub use v3::{
    ABI_V3_REVISIONS, ABI_VERSION_V3, LoadedV3, V3Failure, V3LoadError,
    check_bundle_v3_compatibility, is_v3_bundle, load_bundle_v3,
};
#[cfg(unix)]
pub use v3::{
    Attachment, Call, CallOptions, Conduit, ConduitItem, CountedCall, EventStager, Frame,
    HOST_MESSAGE_BYTES, HostDispatch, HostRpc, Incoming, LazyV3Loader, NativeTools, Payload,
    PreparedApi, PreparedApiReply, RUNTIME_HOST_INTERFACES, Reply, ShutdownReport, Slab,
    ToolBatchMetrics, V3Client, decode_v3_event, decode_v3_message, encode_v3_message,
    has_v3_library_available, load_bundle_v3_from_path, load_bundle_v3_with_host, prepare_v3_tools,
    prepare_v3_tools_lazy, register_v3_tools, reserve_v3_scope_token, runtime_host_rpc,
    runtime_host_rpc_with_events, stateful_reducer_lazy, wire_actor_claim, wire_model_ref,
};
