//! Lockstep Native Runtime ABI v2 for `hya` native bundles.
//!
//! This crate defines the zero-pollution host/bundle boundary:
//! - [`HostRuntime`] and its seven sub-traits (`HostSessionStore`,
//!   `HostBundleStorage`, `HostTurnRunner`, `HostModelCaller`, `HostEventBus`,
//!   `HostCatalogReader`, `HostExtensionRegistry`),
//! - Native extension traits (`NativeService`, `NativeHook`,
//!   `NativeBundleApiHandler`, `ProjectionReducer`, `UriSchemaHandler`,
//!   `NativeDriver`),
//! - Lockstep ABI v2 digest verification, [`NativePluginContext`],
//!   [`NativeRegistrations`], and [`export_native_bundle_v2!`].
//!
//! The boundary consists of this crate, `hya-proto`, `hya-tool`, and
//! `hya-provider` without its HTTP client.

mod abi;
mod error;
mod extensions;
mod host;
mod scoped;
mod state;

pub use abi::{
    ABI_CONTRACT_DEPENDENCIES, ABI_DEPENDENCIES, ABI_SEMVER, ABI_VERSION_V2, AbiDigestFn,
    IntoRegistrationResult, NativeAbiV2, NativePluginContext, NativeRegistrations, RUSTC_VERSION,
    RegisterV2Fn, SYMBOL_ABI_V2, SYMBOL_REGISTER_V2, SYMBOL_SHARE_DEADLINE_V2,
    SYMBOL_WITH_RUNTIME_V2, ShareDeadlineFn, TARGET_TRIPLE, UPSTREAM_ABI_SOURCES, WithRuntimeFn,
    abi_contract_digest_v2, abi_contract_digest_v2_hex, abi_digest_v2, abi_digest_v2_hex,
    abi_id_v2, deadline_cell_v2, share_deadline_v2, with_runtime_v2,
};
pub use error::{AbiError, HostError};
pub use extensions::{
    DriverReport, DriverRequest, DriverRunOutcome, ExtensionEventContext, HeadlessRunPhase,
    HookPoint, NativeApiEndpoint, NativeBundleApiHandler, NativeBundleApiReply,
    NativeBundleApiRequest, NativeChatParamsInput, NativeCommandBeforeInput,
    NativeCommandBeforeOutcome, NativeCompactionAfterInput, NativeCompactionBeforeInput,
    NativeCompactionDecision, NativeCompactionTrigger, NativeDriver, NativeHeadlessRunInput,
    NativeHook, NativeMessageUserBeforeInput, NativeModelFallbackInput,
    NativePermissionApproveInput, NativeService, NativeSessionCloseInput,
    NativeSessionLifecycleInput, NativeSessionRestoreInput, NativeStreamPermit,
    NativeStreamPermitInput, NativeTextCompleteInput, NativeToolAfterInput, NativeToolAfterOutcome,
    NativeToolBeforeInput, NativeToolBeforeOutcome, NativeToolResult, NativeTurnAdmitInput,
    NativeTurnAdmitOutcome, NativeTurnStopInput, ProjectionReducer, SHELL_COMMAND, ServiceHealth,
    ToolOutputOverride, ToolVisibilityInput, ToolVisibilityOutcome, UriContent, UriResolveCtx,
    UriSchemaHandleAdapter, UriSchemaHandler, adapt_uri_schema_handler, is_declared_hook_point,
};
pub use host::{
    AgentCallOptions, AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult,
    BundleCatalogSummary, BundleClaimLease, BundleClaimRequest, BundleStateEntry, ExtensionEntry,
    ExtensionKind, HostBundleStorage, HostCatalogReader, HostEventBus, HostExtensionRegistry,
    HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner, ModelCallRequest,
    ModelCallResponse, ModelCatalogEntry, ModelCatalogSnapshot, ModelRouteEntry, ModelStreamChunk,
    ModelToolCall, ModelWindowInfo, ResolvedModelRoute, ResolvedModelRouteCandidate, SIDECAR_LOST,
    ScopeCatalogSnapshot, SessionListFilter, SessionSummaryMeta, TurnAdmission, TurnOutcome,
    TurnRouteFailureClass, TurnRouteOutcome, TurnSpawnRequest, TurnStart, TurnStartRequest,
    TurnStatus,
};
pub use hya_proto;
/// Claim namespace of the fences `run_turn` and `append_batch` accept.
pub use hya_proto::SESSION_FENCE_CLAIMS;
/// Bundle data exchanged across Native ABI v2.
pub use hya_proto::bundle::*;
pub use hya_provider;
pub use hya_tool;
pub use hya_tool::rewrite::*;
pub use scoped::ScopedHostRuntime;
pub use state::StateEdit;
