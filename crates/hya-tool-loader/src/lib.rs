//! Host-side loading of native bundles.
//! ABI v2 uses [`load_native_bundle`] to register tools under its
//! `resources.tools` descriptors. ABI v3 uses [`load_bundle_v3`] to
//! negotiate wire registrations.

mod library;
mod v2;
mod v2_tools;
mod v3;

pub use hya_runtime_abi::{
    AbiError, HostRuntime, NativeAbiV2, NativePluginContext, NativeRegistrations,
};
pub use library::PREBUILT_BUNDLES_DIR_ENV;
pub use v2::{MinimalHostRuntime, load_v2, load_v2_from_path, noop_host_runtime};
pub use v2_tools::{
    LoadError, load_installed_native_bundle, load_native_bundle, tool_effect_selector,
};
#[cfg(unix)]
pub use v3::conformance;
pub use v3::{
    ABI_V3_REVISIONS, ABI_VERSION_V3, LoadedV3, V3Failure, V3LoadError,
    check_bundle_v3_compatibility, is_v3_bundle, load_bundle_v3,
};
#[cfg(unix)]
pub use v3::{
    Attachment, Call, CallOptions, Conduit, ConduitItem, CountedCall, EventStager, Frame,
    HOST_MESSAGE_BYTES, HostDispatch, HostRpc, Incoming, Payload, PreparedApi, PreparedApiReply,
    Reply, ShutdownReport, Slab, ToolBatchMetrics, V3Client, decode_v3_event, decode_v3_message,
    encode_v3_message, load_bundle_v3_with_host, register_v3_tools, reserve_v3_scope_token,
    runtime_host_rpc, runtime_host_rpc_with_events, wire_actor_claim, wire_model_ref,
};
