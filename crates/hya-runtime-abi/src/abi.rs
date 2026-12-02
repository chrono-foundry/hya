//! Lockstep Rust ABI v2 descriptor, digest, registration container, and export macro.

use std::fmt::Display;
use std::sync::Arc;

use hya_provider::{CompactWire, Protocol, ProviderAuthFlow, ProviderKindEntry};
use hya_tool::rewrite::Rewriter;
use hya_tool::{PostWriteNormalizer, PostWritePlane, Tool, ToolCtx, ToolError};
use sha2::{Digest, Sha256};

use crate::extensions::{
    NativeBundleApiHandler, NativeDriver, NativeHook, NativeService, ProjectionReducer,
    UriSchemaHandler,
};
use crate::host::HostRuntime;
use crate::{AbiError, HostError};

/// Major version of the lockstep native runtime ABI.
pub const ABI_VERSION_V2: u32 = 2;

/// Independently iterated Semantic Version of the Native Runtime ABI contract.
///
/// Bumped only when the ABI contract or cross-boundary dependency/toolchain
/// surface changes; `hya` host releases that leave the ABI intact keep this
/// value unchanged.
pub const ABI_SEMVER: &str = "2.1.0";

/// Resolved target-specific ABI dependency fingerprint (`name=version:features;...`).
pub const ABI_DEPENDENCIES: &str = env!("HYA_ABI_DEPENDENCIES");

/// Platform-independent ABI dependency contract (`name=version:features;...`).
pub const ABI_CONTRACT_DEPENDENCIES: &str = env!("HYA_ABI_CONTRACT_DEPENDENCIES");

/// Full Cargo target triple of this build.
pub const TARGET_TRIPLE: &str = env!("HYA_ABI_TARGET");

/// Compiler identity reported by `rustc -V`.
pub const RUSTC_VERSION: &str = env!("HYA_RUSTC");

/// NUL-terminated C symbol name returning the 32-byte lockstep ABI v2 digest.
pub const SYMBOL_ABI_V2: &[u8] = b"hya_native_abi_v2\0";

/// NUL-terminated C symbol name entering the bundle's Tokio runtime to poll a future.
pub const SYMBOL_WITH_RUNTIME_V2: &[u8] = b"hya_native_with_runtime_v2\0";

/// NUL-terminated C symbol name adopting the host's process run-deadline cell.
pub const SYMBOL_SHARE_DEADLINE_V2: &[u8] = b"hya_native_share_deadline_v2\0";

/// NUL-terminated C symbol name invoking bundle registration with [`NativePluginContext`].
pub const SYMBOL_REGISTER_V2: &[u8] = b"hya_native_register_v2\0";

/// C function signature for [`SYMBOL_ABI_V2`].
pub type AbiDigestFn = unsafe extern "C" fn(*mut u8);

/// C function signature for [`SYMBOL_WITH_RUNTIME_V2`].
pub type WithRuntimeFn = unsafe extern "C" fn(
    *const libc::c_void,
    unsafe extern "C" fn(*mut libc::c_void),
    *mut libc::c_void,
);

/// C function signature for [`SYMBOL_SHARE_DEADLINE_V2`].
pub type ShareDeadlineFn = unsafe extern "C" fn(*const libc::c_void);

/// C function signature for [`SYMBOL_REGISTER_V2`].
pub type RegisterV2Fn = unsafe extern "C" fn(
    *const NativePluginContext,
    *mut NativeRegistrations,
    *mut Option<String>,
) -> i32;

/// Metadata and symbol descriptors for Native ABI v2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeAbiV2 {
    /// ABI version number (`2`).
    pub version: u32,
    /// Lockstep 32-byte digest for this host/bundle build.
    pub digest: [u8; 32],
}

impl NativeAbiV2 {
    /// Return the ABI v2 descriptor for the current build.
    #[must_use]
    pub fn current() -> Self {
        Self {
            version: ABI_VERSION_V2,
            digest: abi_digest_v2(),
        }
    }
}

/// Host-supplied context handed to a native bundle during `hya_native_register_v2`.
#[derive(Clone)]
pub struct NativePluginContext {
    bundle_id: String,
    host_runtime: Arc<dyn HostRuntime>,
    host_version: Option<String>,
}

impl NativePluginContext {
    /// Construct a new registration context for `bundle_id`.
    #[must_use]
    pub fn new(bundle_id: impl Into<String>, host_runtime: Arc<dyn HostRuntime>) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            host_runtime,
            host_version: None,
        }
    }

    /// Attach the running host's release version to this registration.
    #[must_use]
    pub fn with_host_version(mut self, version: impl Into<String>) -> Self {
        self.host_version = Some(version.into());
        self
    }

    /// Running host release version, when provided by the loader.
    #[must_use]
    pub fn host_version(&self) -> Option<&str> {
        self.host_version.as_deref()
    }

    /// Stable bundle identity being registered (e.g. `hya/goal`).
    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle_id
    }

    /// Host runtime handle providing access to all host capability planes.
    #[must_use]
    pub fn runtime(&self) -> &Arc<dyn HostRuntime> {
        &self.host_runtime
    }
}

/// Complete set of native extensions registered by one ABI v2 bundle.
#[derive(Default)]
pub struct NativeRegistrations {
    /// Model-callable tools.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Context rewriter extensions.
    pub rewriters: Vec<Arc<dyn Rewriter>>,
    /// Managed background services.
    pub services: Vec<Arc<dyn NativeService>>,
    /// Runtime lifecycle and execution hooks.
    pub hooks: Vec<Arc<dyn NativeHook>>,
    /// Bundle HTTP/gRPC API request handlers.
    pub api_handlers: Vec<Arc<dyn NativeBundleApiHandler>>,
    /// Event-log projection reducers for `Event::Extension`.
    pub projection_reducers: Vec<Arc<dyn ProjectionReducer>>,
    /// Custom URI scheme handlers for `HandleRouter`.
    pub uri_schema_handlers: Vec<Arc<dyn UriSchemaHandler>>,
    /// Hook points this bundle declares, as local names; the host namespaces
    /// them as `<bundle-id>:<name>` so other bundles can implement them.
    pub hook_points: Vec<String>,
    /// Drivers that own a session run (namespaced `<bundle-id>:<name>`).
    pub drivers: Vec<Arc<dyn NativeDriver>>,
    /// Provider kinds: a config `kind` label's wire protocol and optional
    /// OAuth flow.
    pub providers: Vec<ProviderKindEntry>,
    /// Generic in-lock post-write file normalizers attached to [`ToolCtx::extensions`].
    pub post_write_normalizers: Vec<Arc<dyn PostWriteNormalizer>>,
}

impl NativeRegistrations {
    /// Create an empty registration container.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return `true` if no registrations of any kind have been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
            && self.rewriters.is_empty()
            && self.services.is_empty()
            && self.hooks.is_empty()
            && self.api_handlers.is_empty()
            && self.projection_reducers.is_empty()
            && self.uri_schema_handlers.is_empty()
            && self.hook_points.is_empty()
            && self.drivers.is_empty()
            && self.providers.is_empty()
            && self.post_write_normalizers.is_empty()
    }

    /// Merge all registrations from `other` into `self`, preserving order.
    pub fn extend(&mut self, other: Self) {
        self.tools.extend(other.tools);
        self.rewriters.extend(other.rewriters);
        self.services.extend(other.services);
        self.hooks.extend(other.hooks);
        self.api_handlers.extend(other.api_handlers);
        self.projection_reducers.extend(other.projection_reducers);
        self.uri_schema_handlers.extend(other.uri_schema_handlers);
        self.hook_points.extend(other.hook_points);
        self.drivers.extend(other.drivers);
        self.providers.extend(other.providers);
        self.post_write_normalizers
            .extend(other.post_write_normalizers);
    }
}

/// Helper trait allowing `export_native_bundle_v2!` blocks to return either
/// `()` or `Result<(), E>`.
pub trait IntoRegistrationResult {
    /// Convert the registration block return value into a diagnostic `Result`.
    fn into_registration_result(self) -> Result<(), String>;
}

impl IntoRegistrationResult for () {
    fn into_registration_result(self) -> Result<(), String> {
        Ok(())
    }
}

impl<E: Display> IntoRegistrationResult for Result<(), E> {
    fn into_registration_result(self) -> Result<(), String> {
        self.map_err(|error| error.to_string())
    }
}

/// Curated source paths hashed by the protocol crate.
pub use hya_proto::NATIVE_ABI_SOURCES as UPSTREAM_ABI_SOURCES;

/// Compute the target- and compiler-independent Native ABI v2 contract digest.
///
/// This digest is identical across supported build targets and changes only
/// when the ABI contract version, cross-boundary dependency contract, or
/// normalized ABI-crossing source files change. Comments, formatting, unit
/// tests (`#[cfg(test)]`), and host-only modules (`scoped.rs`,
/// `hya-tool/src/registry.rs`, `hya-tool/src/permission/policy.rs`,
/// `hya-provider/src/registry.rs`) are excluded.
#[must_use]
pub fn abi_contract_digest_v2() -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"hya.runtime.native-bundle-abi-contract/v2");
    hash.update(ABI_VERSION_V2.to_be_bytes());
    hash.update(ABI_SEMVER.as_bytes());
    hash.update([0]);
    hash.update(ABI_CONTRACT_DEPENDENCIES.as_bytes());
    hash.update([0]);

    for (name, raw) in [
        ("lib.rs", include_bytes!("lib.rs").as_slice()),
        ("error.rs", include_bytes!("error.rs").as_slice()),
        ("host.rs", include_bytes!("host.rs").as_slice()),
        ("extensions.rs", include_bytes!("extensions.rs").as_slice()),
        ("abi.rs", include_bytes!("abi.rs").as_slice()),
    ] {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(hya_proto::abi_norm::normalize_abi_source(raw));
        hash.update([0xff]);
    }
    for source in hya_tool::tool::NATIVE_ABI_SOURCES {
        hash.update(hya_proto::abi_norm::normalize_abi_source(source));
        hash.update([0xff]);
    }
    hash.update(hya_proto::abi_norm::normalize_abi_source(
        hya_tool::post_write::NATIVE_ABI_SOURCE,
    ));
    hash.update([0xff]);
    hash.update(hya_proto::NATIVE_ABI_DIGEST);
    hash.update(hya_provider::NATIVE_ABI_DIGEST);
    hash.finalize().into()
}

/// Target-independent ABI v2 contract digest as lowercase hexadecimal.
#[must_use]
pub fn abi_contract_digest_v2_hex() -> String {
    format!(
        "{:064x}",
        sha2::digest::Output::<Sha256>::from(abi_contract_digest_v2())
    )
}

/// Compute the lockstep ABI v2 digest verified before any Rust object crosses
/// the host/bundle FFI boundary.
///
/// The digest covers:
/// - the ABI v2 domain separator, major version, and independent [`ABI_SEMVER`],
/// - the compiler identity captured by the local build script,
/// - the full Cargo target triple and cross-boundary dependency versions and features,
/// - sizes and alignments of every ABI-crossing context, registration, domain, and trait object type,
/// - the normalized contract digest ([`abi_contract_digest_v2`]) spanning the four boundary crates.
#[must_use]
pub fn abi_digest_v2() -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"hya.runtime.native-bundle-abi/v2");
    hash.update(ABI_VERSION_V2.to_be_bytes());
    hash.update(ABI_SEMVER.as_bytes());
    hash.update([0]);
    hash.update(RUSTC_VERSION.as_bytes());
    hash.update([0]);
    hash.update(TARGET_TRIPLE.as_bytes());
    hash.update([0]);
    hash.update(ABI_DEPENDENCIES.as_bytes());
    hash.update([0]);

    record_layout::<NativePluginContext>(&mut hash);
    record_layout::<NativeRegistrations>(&mut hash);
    record_layout::<HostError>(&mut hash);
    record_layout::<AbiError>(&mut hash);
    record_layout::<Arc<dyn HostRuntime>>(&mut hash);
    record_layout::<Arc<dyn Tool>>(&mut hash);
    record_layout::<Arc<dyn Rewriter>>(&mut hash);
    record_layout::<Arc<dyn NativeService>>(&mut hash);
    record_layout::<Arc<dyn NativeHook>>(&mut hash);
    record_layout::<Arc<dyn NativeBundleApiHandler>>(&mut hash);
    record_layout::<Arc<dyn ProjectionReducer>>(&mut hash);
    record_layout::<Arc<dyn UriSchemaHandler>>(&mut hash);
    record_layout::<Arc<dyn NativeDriver>>(&mut hash);
    record_layout::<ProviderKindEntry>(&mut hash);
    record_layout::<Arc<dyn PostWriteNormalizer>>(&mut hash);
    record_layout::<PostWritePlane>(&mut hash);
    record_layout::<Arc<dyn Protocol>>(&mut hash);
    record_layout::<&dyn CompactWire>(&mut hash);
    record_layout::<Arc<dyn ProviderAuthFlow>>(&mut hash);
    record_layout::<ToolCtx>(&mut hash);
    record_layout::<ToolError>(&mut hash);
    record_layout::<hya_proto::Event>(&mut hash);
    record_layout::<hya_proto::Envelope>(&mut hash);
    record_layout::<hya_proto::Projection>(&mut hash);
    record_layout::<hya_proto::bundle::Bundle>(&mut hash);
    record_layout::<hya_proto::bundle::PreparedAgent>(&mut hash);
    record_layout::<tokio::runtime::Handle>(&mut hash);
    record_layout::<Option<String>>(&mut hash);

    hash.update(abi_contract_digest_v2());
    hash.finalize().into()
}

/// Full lockstep ABI v2 digest as lowercase hexadecimal.
#[must_use]
pub fn abi_digest_v2_hex() -> String {
    format!(
        "{:064x}",
        sha2::digest::Output::<Sha256>::from(abi_digest_v2())
    )
}

/// Short ABI v2 identifier for naming release artifacts.
#[must_use]
pub fn abi_id_v2() -> String {
    format!("v2-{}", &abi_digest_v2_hex()[..16])
}

fn record_layout<T>(hash: &mut Sha256) {
    hash.update(std::mem::size_of::<T>().to_be_bytes());
    hash.update(std::mem::align_of::<T>().to_be_bytes());
}

/// Enter the bundle's Tokio runtime while synchronously polling one native future.
///
/// The callback must poll one future synchronously before returning. The host
/// runtime and its task-local context remain active; the bundle runtime drives
/// its own I/O. A failed bundle runtime build falls back to the host handle.
///
/// # Safety
///
/// `handle` must point to a live `tokio::runtime::Handle` from the matching
/// lockstep build, and `callback` must accept `state` without retaining it
/// after returning.
pub unsafe fn with_runtime_v2(
    handle: *const libc::c_void,
    callback: unsafe extern "C" fn(*mut libc::c_void),
    state: *mut libc::c_void,
) {
    static BUNDLE_RUNTIME: std::sync::OnceLock<Option<tokio::runtime::Runtime>> =
        std::sync::OnceLock::new();
    let runtime = BUNDLE_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .ok()
    });
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(runtime) = runtime {
            let _guard = runtime.enter();
            // SAFETY: caller guarantees `state` is live for this synchronous call.
            unsafe { callback(state) };
        } else {
            // SAFETY: the host passes a live Handle whose ABI was checked before
            // invoking this export.
            let handle = unsafe { &*handle.cast::<tokio::runtime::Handle>() };
            let _guard = handle.enter();
            // SAFETY: caller guarantees `state` is live for this synchronous call.
            unsafe { callback(state) };
        }
    }));
}

/// Adopt the host's run deadline and unbudgeted job registry inside this
/// native bundle's copy of `hya-tool`; the host calls it once, right after
/// loading the library.
///
/// # Safety
///
/// `cell` must point to the host's process deadline cell from the matching
/// lockstep build; it lives for the process.
pub unsafe fn share_deadline_v2(cell: *const libc::c_void) {
    // SAFETY: the checked host passes its 'static cell of the same layout.
    hya_tool::deadline::adopt(unsafe { &*cell.cast::<hya_tool::deadline::ProcessDeadline>() });
}

/// Return the host's process-lifetime deadline cell pointer for passing to
/// `hya_native_share_deadline_v2`.
#[doc(hidden)]
#[must_use]
pub fn deadline_cell_v2() -> *const std::ffi::c_void {
    std::ptr::from_ref(hya_tool::deadline::cell()).cast()
}

/// Export the four unified Lockstep Native ABI v2 symbols for a native bundle.
///
/// Forms supported:
/// - `export_native_bundle_v2!(|ctx, out| { ... });` (block evaluates to `()` or `Result<(), E>`)
/// - `export_native_bundle_v2!(|out| { ... });` (block evaluates to `()` or `Result<(), E>`)
#[macro_export]
macro_rules! export_native_bundle_v2 {
    (|$ctx:ident, $out:ident| $register:block) => {
        /// Report the lockstep ABI v2 digest before any Rust object crosses the FFI boundary.
        ///
        /// # Safety
        ///
        /// `out` must point to a writable array of at least 32 bytes, or be null.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn hya_native_abi_v2(out: *mut u8) {
            if out.is_null() {
                return;
            }
            let digest = $crate::abi_digest_v2();
            // SAFETY: caller guarantees `out` points to 32 writable bytes.
            unsafe { ::std::ptr::copy_nonoverlapping(digest.as_ptr(), out, digest.len()) };
        }

        /// Poll one native future while this library's Tokio runtime TLS is entered.
        ///
        /// # Safety
        ///
        /// `handle` and `state` must remain valid for the duration of `callback`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn hya_native_with_runtime_v2(
            handle: *const ::std::ffi::c_void,
            callback: unsafe extern "C" fn(*mut ::std::ffi::c_void),
            state: *mut ::std::ffi::c_void,
        ) {
            // SAFETY: host checked ABI v2 digest prior to invoking this export.
            unsafe { $crate::with_runtime_v2(handle, callback, state) };
        }

        /// Adopt the host's run-deadline cell inside this library's `hya-tool` copy.
        ///
        /// # Safety
        ///
        /// `cell` must point to the host's process-lifetime deadline cell.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn hya_native_share_deadline_v2(cell: *const ::std::ffi::c_void) {
            // SAFETY: host checked ABI v2 digest prior to invoking this export.
            unsafe { $crate::share_deadline_v2(cell) };
        }

        /// Register this bundle's native extensions into `out` using `ctx`.
        ///
        /// # Safety
        ///
        /// `ctx`, `out`, and `error_out` (if non-null) must be valid pointers
        /// created by a host whose ABI v2 digest matched `hya_native_abi_v2`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn hya_native_register_v2(
            ctx: *const $crate::NativePluginContext,
            out: *mut $crate::NativeRegistrations,
            error_out: *mut ::std::option::Option<::std::string::String>,
        ) -> i32 {
            // SAFETY: host verified ABI v2 digest before invoking registration.
            let (Some($ctx), Some($out)) = (unsafe { ctx.as_ref() }, unsafe { out.as_mut() })
            else {
                if let Some(err_slot) = unsafe { error_out.as_mut() } {
                    *err_slot = ::std::option::Option::Some(
                        "null NativePluginContext or NativeRegistrations pointer".to_string(),
                    );
                }
                return -1;
            };
            let caught = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| $register));
            match caught {
                ::std::result::Result::Ok(result) => {
                    match $crate::IntoRegistrationResult::into_registration_result(result) {
                        ::std::result::Result::Ok(()) => 0,
                        ::std::result::Result::Err(message) => {
                            // SAFETY: `error_out` is either null or a live `Option<String>`.
                            if let Some(err_slot) = unsafe { error_out.as_mut() } {
                                *err_slot = ::std::option::Option::Some(message);
                            }
                            1
                        }
                    }
                }
                ::std::result::Result::Err(payload) => {
                    let message = if let Some(msg) = payload.downcast_ref::<&str>() {
                        format!("native bundle registration panicked: {msg}")
                    } else if let Some(msg) = payload.downcast_ref::<::std::string::String>() {
                        format!("native bundle registration panicked: {msg}")
                    } else {
                        "native bundle registration panicked".to_string()
                    };
                    // SAFETY: `error_out` is either null or a live `Option<String>`.
                    if let Some(err_slot) = unsafe { error_out.as_mut() } {
                        *err_slot = ::std::option::Option::Some(message);
                    }
                    -2
                }
            }
        }
    };
    (|$out:ident| $register:block) => {
        $crate::export_native_bundle_v2!(|_ctx, $out| $register);
    };
}
