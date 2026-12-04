//! Native ABI v3 library staging and bootstrap negotiation.

#[cfg(unix)]
use hya_bundle::PreparedNativeCapability;
use hya_bundle::{Bundle, PreparedRuntimeKind};
use thiserror::Error;

use hya_native_v3_wire::{ffi, wire::handshake::DescribeResponse};

#[cfg(unix)]
mod conduit;
#[cfg(unix)]
pub mod conformance;
#[cfg(unix)]
mod control;
#[cfg(unix)]
mod generation;
#[cfg(unix)]
mod host_services;
#[cfg(unix)]
mod payload;
#[cfg(unix)]
mod reducer;
#[cfg(unix)]
mod rpc;
#[cfg(unix)]
mod tool;
#[cfg(unix)]
pub(crate) use tool::{register_v3_tools, wire_actor_claim};

#[cfg(unix)]
pub(crate) use conduit::{Conduit, ConduitItem};
#[cfg(unix)]
pub(crate) use generation::V3Client;
pub(crate) use host_services::HOST_MESSAGE_BYTES;
pub(crate) use host_services::PreparedApi;
pub(crate) use host_services::PreparedApiReply;
pub(crate) use host_services::decode_v3_event;
#[cfg(unix)]
pub use host_services::decode_v3_message;
pub(crate) use host_services::encode_v3_message;
pub(crate) use host_services::runtime_host_rpc;
pub(crate) use host_services::runtime_host_rpc_with_events;
pub(crate) use host_services::wire_model_ref;
pub(crate) use payload::Payload;
#[cfg(unix)]
pub use payload::{Attachment, Slab};
#[cfg(unix)]
pub(crate) use rpc::{
    Call, CallOptions, EventStager, HostDispatch, HostRpc, Incoming, Reply, reserve_v3_scope_token,
};

/// The native ABI major used by the C loader.
pub const ABI_VERSION_V3: u32 = ffi::ABI_MAJOR;

/// Revisions implemented by the native v3 host on this platform.
pub const ABI_V3_REVISIONS: &[(&str, u32, u32)] = if cfg!(unix) {
    hya_native_v3_wire::dispatch::REVISIONS
} else {
    &[]
};

/// Check manifest ABI requirements without opening a native library.
pub(crate) fn check_bundle_v3_compatibility(bundle: &Bundle) -> Result<(), V3LoadError> {
    let Some(runtime) = bundle
        .runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
    else {
        return Ok(());
    };
    let failure = |failure| V3LoadError {
        bundle: bundle.identity().id.clone(),
        failure,
    };
    hya_bundle::require_native_abi(&bundle.identity().id, runtime.abi_version)
        .map_err(|error| failure(V3Failure::Library(error.to_string())))?;
    if !cfg!(unix) {
        return Err(failure(V3Failure::Library(
            "ABI v3 dynamic loading requires Unix".into(),
        )));
    }
    if let Some(artifact) = bundle.runtime().and_then(|rt| rt.native_artifact.as_ref())
        && (artifact.abi_version != ABI_VERSION_V3 || artifact.target != hya_version::TARGET)
    {
        return Err(failure(V3Failure::Library(format!(
            "native artifact declares ABI {} on {}, expected ABI {ABI_VERSION_V3} on {}",
            artifact.abi_version,
            artifact.target,
            hya_version::TARGET,
        ))));
    }
    if let Some(metadata) = hya_bundle::native_v3_metadata(bundle)
        .map_err(|error| failure(V3Failure::Library(error.to_string())))?
    {
        metadata
            .check_host(ABI_V3_REVISIONS)
            .map_err(|error| failure(V3Failure::Interface(error)))?;
    }
    Ok(())
}

/// A successfully negotiated bundle generation.
pub(crate) struct LoadedV3 {
    /// The bundle's manifest, including descriptors and concurrency metadata.
    pub description: DescribeResponse,
    /// Preferred encoding for host calls after bootstrap.
    pub encoding: hya_native_v3_wire::wire::Encoding,
    /// Negotiated interface and handle pairs, in declaration order.
    pub registrations: Vec<(u32, u64)>,
    /// Host-to-bundle conduits granted during negotiation.
    pub conduits: Vec<hya_native_v3_wire::wire::handshake::ConduitGrant>,
    #[cfg(unix)]
    grants: Vec<hya_native_v3_wire::wire::handshake::InterfaceGrant>,
    #[cfg(unix)]
    lifecycle: std::sync::Arc<generation::Lifecycle>,
}

#[cfg(unix)]
impl LoadedV3 {
    /// Whether the bundle negotiated a reverse interface.
    pub(crate) fn granted(&self, id: u32) -> bool {
        self.grants.iter().any(|grant| grant.interface_id == id)
    }
}

impl std::fmt::Debug for LoadedV3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedV3")
            .field("description", &self.description)
            .field("encoding", &self.encoding)
            .field("registrations", &self.registrations)
            .finish_non_exhaustive()
    }
}

/// A v3 library failed to load or negotiate with this host.
#[derive(Debug, Error)]
#[error("load {bundle} (ABI v3): {failure}")]
pub(crate) struct V3LoadError {
    /// The bundle's prepared identity.
    pub bundle: String,
    /// The specific handshake or loading failure.
    #[source]
    pub failure: V3Failure,
}

/// Structured reasons a v3 library cannot activate.
#[derive(Debug, Error)]
pub(crate) enum V3Failure {
    /// A declared host interface cannot be satisfied.
    #[error(transparent)]
    Interface(#[from] hya_bundle::MissingNativeV3Interface),
    /// The library is missing, cannot be staged or cannot be opened.
    #[error("{0}")]
    Library(String),
    /// The verified library bytes differ from the declared digest.
    #[error("library SHA-256 mismatch: expected {expected}, got {actual}")]
    Sha256 {
        /// Declared SHA-256.
        expected: String,
        /// Computed SHA-256.
        actual: String,
    },
    /// A table reported a different ABI major.
    #[error("{table} abi_major {actual}, expected {ABI_VERSION_V3}")]
    Major {
        /// Side whose header was invalid.
        table: &'static str,
        /// Advertised major.
        actual: u32,
    },
    /// A bootstrap table does not contain the mandatory prefix.
    #[error("{table} struct_size {actual}, expected {minimum}..={capacity} bytes")]
    TableSize {
        /// Side whose table was invalid.
        table: &'static str,
        /// Advertised table size in bytes.
        actual: usize,
        /// Required prefix length.
        minimum: usize,
        /// Capacity of the receiving allocation.
        capacity: usize,
    },
    /// Describe or Negotiate returned malformed data.
    #[error("malformed {method} handshake manifest: {detail}")]
    Manifest {
        /// Bootstrap operation.
        method: &'static str,
        /// Field or encoding error.
        detail: String,
    },
    /// The entry or bootstrap call returned a non-OK C status.
    #[error("{method} returned status {code}: {message}")]
    Status {
        /// Operation that failed.
        method: &'static str,
        /// C status code.
        code: ffi::StatusCode,
        /// Diagnostic reported by the bundle.
        message: String,
    },
    /// A bootstrap call returned without completing before the wait expired.
    #[error("{method} handshake did not complete within {timeout:?}")]
    Timeout {
        /// Bootstrap operation.
        method: &'static str,
        /// Maximum completion wait.
        timeout: std::time::Duration,
    },
    /// A required interface is unavailable or its host revision is too low.
    #[error(
        "required interface {interface} revision {required} unavailable (host revision {available:?}, minimum host release {min_host_release}, status FAILED_PRECONDITION)"
    )]
    RequiredInterface {
        /// Fully qualified service name.
        interface: String,
        /// Minimum revision requested by the bundle.
        required: u32,
        /// Revision offered by this host, if any.
        available: Option<u32>,
        /// First supporting host release, or an explicit unknown diagnostic.
        min_host_release: String,
    },
}

impl V3Failure {
    /// Whether negotiation explicitly rejected the host's capabilities.
    pub(crate) fn rejects_host(&self) -> bool {
        matches!(
            self,
            Self::RequiredInterface { .. }
                | Self::Status {
                    method: "Negotiate",
                    code: ffi::STATUS_FAILED_PRECONDITION,
                    ..
                }
        )
    }
}

/// Whether a prepared bundle selects the v3 loader.
pub(crate) fn is_v3_bundle(bundle: &Bundle) -> bool {
    bundle.runtime().is_some_and(|runtime| {
        runtime.kind == PreparedRuntimeKind::Native && runtime.abi_version == Some(ABI_VERSION_V3)
    })
}

/// Stage and negotiate a v3 bundle's embedded library, including project source
/// catalogs where the resource digest serves as the declared SHA-256.
/// Inspection negotiates supported runtime interfaces with a minimal host.
/// Session engines supply the live runtime through `load_bundle_v3_with_host`.
///
/// # Errors
/// The library is missing or incompatible, its digest differs, or the
/// bootstrap exchange is invalid.
pub(crate) fn load_bundle_v3(bundle: &Bundle) -> Result<LoadedV3, V3LoadError> {
    #[cfg(unix)]
    return load_bundle_v3_with_host(
        bundle,
        runtime_host_rpc(
            &bundle.identity().id,
            crate::tool_loader::noop_host_runtime(),
            None,
        ),
    );
    #[cfg(not(unix))]
    Err(V3LoadError {
        bundle: bundle.identity().id.clone(),
        failure: V3Failure::Library("ABI v3 dynamic loading requires Unix".into()),
    })
}

/// Stage and negotiate a bundle with application-supplied reverse RPCs.
///
/// # Errors
/// Loading or handshake negotiation fails, or a required interface is absent.
#[cfg(unix)]
pub(crate) fn load_bundle_v3_with_host(
    bundle: &Bundle,
    rpc: HostRpc,
) -> Result<LoadedV3, V3LoadError> {
    check_bundle_v3_compatibility(bundle)?;
    let identity = bundle.identity();
    let load = || {
        let metadata = hya_bundle::native_v3_metadata(bundle)
            .map_err(|error| V3Failure::Library(error.to_string()))?;
        let runtime = bundle.runtime().filter(|_| is_v3_bundle(bundle));
        let library = runtime
            .and_then(|runtime| runtime.library.as_deref())
            .ok_or_else(|| V3Failure::Library("v3 runtime declares no `library`".into()))?;
        let resource = bundle
            .extensions()
            .iter()
            .find(|resource| resource.source_path == library && resource.binary_base64.is_some())
            .ok_or_else(|| {
                V3Failure::Library(format!("package carries no library at {library}"))
            })?;
        let artifact = runtime.and_then(|runtime| runtime.native_artifact.as_ref());
        let payload = resource
            .source_bytes()
            .map_err(|error| V3Failure::Library(error.to_string()))?;
        platform::load(
            &payload,
            artifact.map_or(&resource.digest, |artifact| &artifact.library_sha256),
            &identity.id,
            &identity.version,
            runtime.is_some_and(|runtime| {
                runtime
                    .capabilities
                    .contains(&PreparedNativeCapability::Providers)
            }),
            rpc,
            metadata.as_ref(),
        )
    };
    load().map_err(|failure| V3LoadError {
        bundle: identity.id.clone(),
        failure,
    })
}

#[cfg(unix)]
#[path = "v3/handshake.rs"]
mod platform;
