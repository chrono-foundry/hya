//! Native ABI v3 library staging and bootstrap negotiation.

use std::fmt;
use std::sync::Arc;

use crate::bundle::{Bundle, PreparedRuntimeKind};
use crate::bundle::{PreparedNativeCapability, PreparedResource};
use hya_native_v3_wire::ffi;
mod failure;
mod library_cache;
mod loaded;
pub(crate) use failure::V3Failure;
pub use failure::V3LoadError;
pub use loaded::LazyV3Loader;
pub use loaded::LoadedV3;

mod bus;
mod completions;
mod control;
mod exports;
mod generation;
mod host_services;
#[path = "v3/handshake.rs"]
mod platform;
mod rpc;
mod scope;

pub use scope::BusLayer;

use hya_native_v3_transport::conduit;
use hya_native_v3_transport::payload;

pub use bus::{BUS_INTERFACE, BusCallPort, BusContext, BusFrame, BusHost};
pub use completions::ToolBatchMetrics;
pub use conduit::{Conduit, ConduitEnd, ConduitItem, Conduits, raw as conduit_raw};
pub use exports::{NativeTools, prepare_v3_tools, prepare_v3_tools_lazy, stateful_reducers_lazy};
pub use generation::TEARDOWN_DEADLINE;
pub use generation::{ShutdownReport, V3Client};
pub use host_services::{
    PACKET_INLINE_TEXT_BUDGET, PreparedApi, PreparedApiReply, RUNTIME_HOST_INTERFACES,
    decode_v3_event, encode_v3_message, encode_v3_message_with_budget, wire_model_ref,
};
pub use host_services::{
    decode_v3_message, runtime_host_rpc, runtime_host_rpc_with_events, runtime_host_rpc_with_ports,
    wire_actor_claim,
};
pub use host_services::{event_kind as v3_event_kind, wire_finish_cause};
pub use payload::Payload;
pub use payload::{Attachment, Slab, Slabs};
pub use rpc::directory::with_bus;
pub use rpc::{
    Call, CallOptions, EventStager, HOST_MESSAGE_BYTES, HostRpc, Incoming, Reply,
    reserve_v3_scope_token,
};

/// The native ABI major used by the C loader.
pub const ABI_VERSION_V3: u32 = ffi::ABI_MAJOR;
const _: () = assert!(ABI_VERSION_V3 == crate::bundle::NATIVE_ABI_MAJOR);

/// Revisions implemented by the native v3 host on this platform.
pub const ABI_V3_REVISIONS: &[(&str, u32, u32)] = if cfg!(unix) {
    hya_native_v3_wire::dispatch::REVISIONS
} else {
    &[]
};

/// Check manifest ABI requirements without opening a native library.
pub fn check_bundle_v3_compatibility(bundle: &Bundle) -> Result<(), V3LoadError> {
    let Some(rt) = bundle
        .runtime()
        .filter(|r| r.kind == PreparedRuntimeKind::Native)
    else {
        return Ok(());
    };
    let err = |failure| V3LoadError {
        bundle: bundle.identity().id.clone(),
        failure,
    };
    let lib = |e: &dyn fmt::Display| err(V3Failure::Library(e.to_string()));
    crate::bundle::check_native_abi(rt.abi_version).map_err(|e| lib(&e))?;
    if !cfg!(unix) {
        return Err(err(V3Failure::Library(
            "ABI v3 dynamic loading requires Unix".into(),
        )));
    }
    if let Some(a) = rt.native_artifact.as_ref()
        && (a.abi_version != ABI_VERSION_V3 || a.target != crate::version::TARGET)
    {
        return Err(err(V3Failure::Library(format!(
            "native artifact declares ABI {} on {}, expected ABI {ABI_VERSION_V3} on {}",
            a.abi_version,
            a.target,
            crate::version::TARGET
        ))));
    }
    if let Some(meta) = bundle.native_v3_metadata().map_err(|e| lib(&e))? {
        meta.check_host(ABI_V3_REVISIONS)
            .map_err(|e| err(V3Failure::Interface(e)))?;
    }
    Ok(())
}

/// Whether a prepared bundle selects the v3 loader.
pub fn is_v3_bundle(bundle: &Bundle) -> bool {
    bundle.runtime().is_some_and(|r| {
        r.kind == PreparedRuntimeKind::Native && r.abi_version == Some(ABI_VERSION_V3)
    })
}

fn v3_library_resource(bundle: &Bundle) -> Result<(&PreparedResource, &str, bool), V3Failure> {
    let rt = bundle.runtime().filter(|_| is_v3_bundle(bundle));
    let lib = rt
        .and_then(|r| r.library.as_deref())
        .ok_or_else(|| V3Failure::Library("v3 runtime declares no `library`".into()))?;
    let res = bundle
        .extensions()
        .iter()
        .find(|r| r.source_path == lib)
        .ok_or_else(|| V3Failure::Library(format!("package carries no library at {lib}")))?;
    let sha = rt
        .and_then(|r| r.native_artifact.as_ref())
        .map_or(res.digest.as_str(), |a| a.library_sha256.as_str());
    let providers = rt.is_some_and(|r| {
        r.capabilities
            .contains(&PreparedNativeCapability::Providers)
    });
    Ok((res, sha, providers))
}

/// Whether a v3 bundle's native library is available inline, mapped, or in cache.
/// `cache_dir` is the extraction directory of the registry that owns the bundle.
/// Without one, the caches of standalone packages are searched.
#[must_use]
pub fn has_v3_library_available(bundle: &Bundle, cache_dir: Option<&std::path::Path>) -> bool {
    let Ok((res, sha, _)) = v3_library_resource(bundle) else {
        return false;
    };
    res.binary_base64.is_some()
        || platform::parse_sha256_hex(sha)
            .ok()
            .and_then(library_cache::cached_handle)
            .is_some()
        || crate::tool_loader::library::find_cached_library_path(sha, cache_dir).is_some()
}

/// Stage and negotiate a v3 bundle's embedded library with a minimal host.
pub fn load_bundle_v3(bundle: &Bundle) -> Result<LoadedV3, V3LoadError> {
    let mut rpc = runtime_host_rpc(
        &bundle.identity().id,
        Arc::new(crate::tool::host_runtime::NoHost),
        None,
    );
    rpc.interfaces.push(BUS_INTERFACE);
    load_bundle_v3_with_host(bundle, None, rpc)
}

/// Stage and negotiate a bundle with application-supplied reverse RPCs.
/// `cache_dir` is the extraction directory of the registry that owns the bundle.
pub fn load_bundle_v3_with_host(
    bundle: &Bundle,
    cache_dir: Option<&std::path::Path>,
    rpc: HostRpc,
) -> Result<LoadedV3, V3LoadError> {
    check_bundle_v3_compatibility(bundle)?;
    let id = bundle.identity();
    (|| {
        let meta = bundle.native_v3_metadata().map_err(V3Failure::Library)?;
        let (res, sha, providers) = v3_library_resource(bundle)?;
        if let Ok(d) = platform::parse_sha256_hex(sha)
            && let Some(h) = library_cache::cached_handle(d)
        {
            return platform::load_from_handle(
                h,
                &id.id,
                &id.version,
                providers,
                rpc,
                meta.as_ref(),
            );
        }
        if let Some(p) = crate::tool_loader::library::find_cached_library_path(sha, cache_dir) {
            return platform::load_from_path(
                &p,
                sha,
                &id.id,
                &id.version,
                providers,
                rpc,
                meta.as_ref(),
            );
        }
        if res.binary_base64.is_none() {
            return Err(V3Failure::Library(format!(
                "package carries no inline library bytes at {} and no cached library for {sha}",
                res.source_path
            )));
        }
        let bytes = res
            .source_bytes()
            .map_err(|e| V3Failure::Library(e.to_string()))?;
        platform::load(
            &bytes,
            sha,
            &id.id,
            &id.version,
            providers,
            rpc,
            meta.as_ref(),
        )
    })()
    .map_err(|failure| V3LoadError {
        bundle: id.id.clone(),
        failure,
    })
}
