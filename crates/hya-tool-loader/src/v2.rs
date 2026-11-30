//! Lockstep Native ABI v2 dynamic-library loader and async runtime bridge.
//!
//! ABI v2 unifies every native bundle extension behind four C symbols
//! (`hya_native_abi_v2`, `hya_native_with_runtime_v2`,
//! `hya_native_share_deadline_v2`, `hya_native_register_v2`) and injects an
//! `Arc<dyn HostRuntime>` into [`NativePluginContext`]. All async methods on
//! registered traits are wrapped so every future poll enters the bundle's
//! Tokio runtime via `hya_native_with_runtime_v2`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use hya_bundle::{FirstPartySource, first_party_bundle, first_party_source, load_first_party};
use hya_proto::{Envelope, ModelRef, SessionId};
use hya_provider::{
    OAuthCredential, OAuthError, OAuthHttpClient, OAuthLoginRequest, ProviderAuthFlow,
    ProviderKindEntry,
};
use hya_runtime_abi::{
    AbiDigestFn, AbiError, DriverReport, DriverRequest, HookPoint, HostError, HostRuntime,
    NativeApiEndpoint, NativeBundleApiHandler, NativeBundleApiReply, NativeBundleApiRequest,
    NativeChatParamsInput, NativeCommandBeforeInput, NativeCommandBeforeOutcome,
    NativeCompactionAfterInput, NativeCompactionBeforeInput, NativeCompactionDecision,
    NativeDriver, NativeHeadlessRunInput, NativeHook, NativeMessageUserBeforeInput,
    NativeModelFallbackInput, NativePermissionApproveInput, NativePluginContext,
    NativeRegistrations, NativeService, NativeSessionCloseInput, NativeSessionLifecycleInput,
    NativeSessionRestoreInput, NativeStreamPermit, NativeStreamPermitInput,
    NativeTextCompleteInput, NativeToolAfterInput, NativeToolAfterOutcome, NativeToolBeforeInput,
    NativeToolBeforeOutcome, NativeTurnAdmitInput, NativeTurnAdmitOutcome, NativeTurnStopInput,
    RegisterV2Fn, SYMBOL_ABI_V2, SYMBOL_REGISTER_V2, SYMBOL_SHARE_DEADLINE_V2,
    SYMBOL_WITH_RUNTIME_V2, ScopedHostRuntime, ServiceHealth, ShareDeadlineFn, ToolVisibilityInput,
    ToolVisibilityOutcome, UriContent, UriResolveCtx, UriSchemaHandler, abi_digest_v2,
    deadline_cell_v2,
};
use hya_tool::rewrite::Rewriter;
use hya_tool::{Action, Decision, Resource, Tool};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::library::{
    LibrarySource, NativeRewriter, NativeTool, RuntimeEntry, library_source,
    poll_future_with_runtime, remove_staged_temp, stage_library, symbol,
};

async fn poll_host_result<T>(
    future: Pin<Box<dyn Future<Output = Result<T, HostError>> + Send + '_>>,
    with_runtime: RuntimeEntry,
) -> Result<T, HostError> {
    let handle = tokio::runtime::Handle::try_current().map_err(|error| {
        HostError::Unavailable(format!(
            "native bundle extension needs a Tokio runtime: {error}"
        ))
    })?;
    poll_future_with_runtime(future, with_runtime, &handle, |message| {
        Err(HostError::Internal(message))
    })
    .await
}

async fn poll_oauth_result<T>(
    future: Pin<Box<dyn Future<Output = Result<T, OAuthError>> + Send + '_>>,
    with_runtime: RuntimeEntry,
) -> Result<T, OAuthError> {
    let handle = tokio::runtime::Handle::try_current().map_err(|error| {
        OAuthError::Protocol(format!(
            "native bundle auth flow needs a Tokio runtime: {error}"
        ))
    })?;
    poll_future_with_runtime(future, with_runtime, &handle, |message| {
        Err(OAuthError::Protocol(message))
    })
    .await
}

// ---------------------------------------------------------------------------
// Async extension adapters wrapping every future poll with `with_runtime`
// ---------------------------------------------------------------------------

struct NativeServiceAdapter {
    bundle_id: String,
    inner: Arc<dyn NativeService>,
    with_runtime: RuntimeEntry,
}

#[async_trait]
impl NativeService for NativeServiceAdapter {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn start(&self, runtime: Arc<dyn HostRuntime>) -> Result<(), HostError> {
        let scoped = ScopedHostRuntime::for_bundle(&self.bundle_id, runtime);
        poll_host_result(self.inner.start(scoped), self.with_runtime).await
    }

    async fn stop(&self) -> Result<(), HostError> {
        poll_host_result(self.inner.stop(), self.with_runtime).await
    }

    async fn health(&self) -> ServiceHealth {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return ServiceHealth::unhealthy("no active Tokio runtime for service health check");
        };
        poll_future_with_runtime(self.inner.health(), self.with_runtime, &handle, |message| {
            ServiceHealth::unhealthy(message)
        })
        .await
    }

    fn is_session_busy(&self, session: SessionId) -> bool {
        self.inner.is_session_busy(session)
    }

    fn cancel_session(&self, session: SessionId) -> bool {
        self.inner.cancel_session(session)
    }

    async fn wait_session_idle(&self, session: SessionId) -> Result<(), HostError> {
        poll_host_result(self.inner.wait_session_idle(session), self.with_runtime).await
    }
}

struct NativeHookAdapter {
    inner: Arc<dyn NativeHook>,
    with_runtime: RuntimeEntry,
}

struct EventCall<'a> {
    hook: &'a dyn NativeHook,
    envelope: &'a Envelope,
}

unsafe extern "C" fn deliver_event(state: *mut libc::c_void) {
    // SAFETY: `with_runtime` invokes this callback synchronously while the
    // caller's `EventCall` is live.
    let call = unsafe { &*state.cast::<EventCall<'_>>() };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call.hook.on_event(call.envelope);
    }));
}

#[async_trait]
impl NativeHook for NativeHookAdapter {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn hook_points(&self) -> &[HookPoint] {
        self.inner.hook_points()
    }

    async fn tool_execute_before(
        &self,
        input: NativeToolBeforeInput,
    ) -> Result<NativeToolBeforeOutcome, HostError> {
        poll_host_result(self.inner.tool_execute_before(input), self.with_runtime).await
    }

    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        poll_host_result(self.inner.tool_execute_after(input), self.with_runtime).await
    }

    async fn tool_visibility(
        &self,
        input: ToolVisibilityInput,
    ) -> Result<ToolVisibilityOutcome, HostError> {
        poll_host_result(self.inner.tool_visibility(input), self.with_runtime).await
    }

    async fn compaction_before(
        &self,
        input: NativeCompactionBeforeInput,
    ) -> Result<NativeCompactionDecision, HostError> {
        poll_host_result(self.inner.compaction_before(input), self.with_runtime).await
    }

    async fn compaction_after(&self, input: NativeCompactionAfterInput) -> Result<(), HostError> {
        poll_host_result(self.inner.compaction_after(input), self.with_runtime).await
    }

    async fn session_start(&self, input: NativeSessionLifecycleInput) -> Result<(), HostError> {
        poll_host_result(self.inner.session_start(input), self.with_runtime).await
    }

    async fn session_end(&self, input: NativeSessionLifecycleInput) -> Result<(), HostError> {
        poll_host_result(self.inner.session_end(input), self.with_runtime).await
    }

    async fn command_execute_before(
        &self,
        input: NativeCommandBeforeInput,
    ) -> Result<NativeCommandBeforeOutcome, HostError> {
        poll_host_result(self.inner.command_execute_before(input), self.with_runtime).await
    }

    async fn message_user_before(
        &self,
        input: NativeMessageUserBeforeInput,
    ) -> Result<String, HostError> {
        poll_host_result(self.inner.message_user_before(input), self.with_runtime).await
    }

    async fn turn_admit(
        &self,
        input: NativeTurnAdmitInput,
    ) -> Result<NativeTurnAdmitOutcome, HostError> {
        poll_host_result(self.inner.turn_admit(input), self.with_runtime).await
    }

    async fn text_complete(&self, input: NativeTextCompleteInput) -> Result<String, HostError> {
        poll_host_result(self.inner.text_complete(input), self.with_runtime).await
    }

    async fn chat_params(&self, input: NativeChatParamsInput) -> Result<Value, HostError> {
        poll_host_result(self.inner.chat_params(input), self.with_runtime).await
    }

    async fn model_fallback(
        &self,
        input: NativeModelFallbackInput,
    ) -> Result<Option<ModelRef>, HostError> {
        poll_host_result(self.inner.model_fallback(input), self.with_runtime).await
    }

    async fn permission_ask(
        &self,
        session: Option<SessionId>,
        action: Action,
        resource: &Resource,
    ) -> Result<Option<Decision>, HostError> {
        poll_host_result(
            self.inner.permission_ask(session, action, resource),
            self.with_runtime,
        )
        .await
    }

    async fn permission_approve(
        &self,
        input: NativePermissionApproveInput,
    ) -> Result<Option<Decision>, HostError> {
        poll_host_result(self.inner.permission_approve(input), self.with_runtime).await
    }

    fn declared_points(&self) -> &[String] {
        self.inner.declared_points()
    }

    async fn invoke_declared(&self, point: &str, input: Value) -> Result<Option<Value>, HostError> {
        poll_host_result(self.inner.invoke_declared(point, input), self.with_runtime).await
    }

    fn is_healthy(&self) -> bool {
        self.inner.is_healthy()
    }

    fn permission_identity(&self) -> Option<[u8; 32]> {
        self.inner.permission_identity()
    }

    fn on_event(&self, envelope: &Envelope) {
        // An observer may spawn work, so it runs inside the runtime bridge
        // like every async method; off a host runtime there is none to enter.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.inner.on_event(envelope);
            return;
        };
        let mut call = EventCall {
            hook: self.inner.as_ref(),
            envelope,
        };
        // SAFETY: `with_runtime` belongs to the checked lockstep library and
        // calls `deliver_event` synchronously before `call` and `handle` drop.
        unsafe {
            (self.with_runtime)(
                (&handle as *const tokio::runtime::Handle).cast(),
                deliver_event,
                (&mut call as *mut EventCall<'_>).cast(),
            );
        }
    }

    async fn model_stream_permit(
        &self,
        input: NativeStreamPermitInput,
    ) -> Result<Option<NativeStreamPermit>, HostError> {
        poll_host_result(self.inner.model_stream_permit(input), self.with_runtime).await
    }

    async fn turn_stop(&self, input: NativeTurnStopInput) -> Result<bool, HostError> {
        poll_host_result(self.inner.turn_stop(input), self.with_runtime).await
    }

    async fn session_close(&self, input: NativeSessionCloseInput) -> Result<(), HostError> {
        poll_host_result(self.inner.session_close(input), self.with_runtime).await
    }

    async fn headless_run(
        &self,
        input: NativeHeadlessRunInput,
    ) -> Result<Option<String>, HostError> {
        poll_host_result(self.inner.headless_run(input), self.with_runtime).await
    }

    async fn session_restore(
        &self,
        input: NativeSessionRestoreInput,
    ) -> Result<Option<String>, HostError> {
        poll_host_result(self.inner.session_restore(input), self.with_runtime).await
    }

    async fn runtime_restored(&self) -> Result<(), HostError> {
        poll_host_result(self.inner.runtime_restored(), self.with_runtime).await
    }
}

struct NativeBundleApiHandlerAdapter {
    inner: Arc<dyn NativeBundleApiHandler>,
    with_runtime: RuntimeEntry,
}

#[async_trait]
impl NativeBundleApiHandler for NativeBundleApiHandlerAdapter {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn endpoints(&self) -> &[NativeApiEndpoint] {
        self.inner.endpoints()
    }

    async fn handle(
        &self,
        request: NativeBundleApiRequest,
    ) -> Result<NativeBundleApiReply, HostError> {
        poll_host_result(self.inner.handle(request), self.with_runtime).await
    }
}

struct UriSchemaHandlerAdapter {
    inner: Arc<dyn UriSchemaHandler>,
    with_runtime: RuntimeEntry,
}

#[async_trait]
impl UriSchemaHandler for UriSchemaHandlerAdapter {
    fn scheme(&self) -> &str {
        self.inner.scheme()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn writable(&self) -> bool {
        self.inner.writable()
    }

    async fn read(&self, ctx: UriResolveCtx<'_>, uri: &str) -> Result<UriContent, HostError> {
        poll_host_result(self.inner.read(ctx, uri), self.with_runtime).await
    }

    async fn write(
        &self,
        ctx: UriResolveCtx<'_>,
        uri: &str,
        content: &str,
    ) -> Result<Value, HostError> {
        poll_host_result(self.inner.write(ctx, uri, content), self.with_runtime).await
    }
}

struct NativeDriverAdapter {
    bundle_id: String,
    inner: Arc<dyn NativeDriver>,
    with_runtime: RuntimeEntry,
}

#[async_trait]
impl NativeDriver for NativeDriverAdapter {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn run(
        &self,
        runtime: Arc<dyn HostRuntime>,
        request: DriverRequest,
        cancel: CancellationToken,
    ) -> Result<DriverReport, HostError> {
        let scoped = ScopedHostRuntime::for_bundle(&self.bundle_id, runtime);
        poll_host_result(self.inner.run(scoped, request, cancel), self.with_runtime).await
    }
}

struct ProviderAuthFlowAdapter {
    inner: Arc<dyn ProviderAuthFlow>,
    with_runtime: RuntimeEntry,
}

#[async_trait]
impl ProviderAuthFlow for ProviderAuthFlowAdapter {
    fn oauth_type(&self) -> &str {
        self.inner.oauth_type()
    }

    fn default_base_url(&self) -> &str {
        self.inner.default_base_url()
    }

    fn default_model(&self) -> &str {
        self.inner.default_model()
    }

    fn supports_loopback(&self) -> bool {
        self.inner.supports_loopback()
    }

    async fn login(
        &self,
        request: OAuthLoginRequest,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError> {
        poll_oauth_result(self.inner.login(request, http), self.with_runtime).await
    }

    async fn refresh(
        &self,
        credential: &OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> Result<OAuthCredential, OAuthError> {
        poll_oauth_result(self.inner.refresh(credential, http), self.with_runtime).await
    }
}

struct NativePostWriteNormalizerAdapter {
    inner: Arc<dyn hya_tool::PostWriteNormalizer>,
    with_runtime: RuntimeEntry,
}

#[async_trait]
impl hya_tool::PostWriteNormalizer for NativePostWriteNormalizerAdapter {
    async fn normalize(&self, workdir: &Path, path: &Path) -> hya_tool::PostWriteOutcome {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return hya_tool::PostWriteOutcome {
                modified: false,
                warnings: vec!["post-write normalizer needs a Tokio runtime".to_string()],
            };
        };
        poll_future_with_runtime(
            self.inner.normalize(workdir, path),
            self.with_runtime,
            &handle,
            |message| hya_tool::PostWriteOutcome {
                modified: false,
                warnings: vec![message],
            },
        )
        .await
    }
}

fn wrap_registrations_with_runtime(
    bundle_id: &str,
    regs: NativeRegistrations,
    with_runtime: RuntimeEntry,
) -> NativeRegistrations {
    NativeRegistrations {
        hook_points: regs.hook_points,
        tools: regs
            .tools
            .into_iter()
            .map(|inner| {
                Arc::new(NativeTool {
                    inner,
                    with_runtime,
                }) as Arc<dyn Tool>
            })
            .collect(),
        rewriters: regs
            .rewriters
            .into_iter()
            .map(|inner| {
                Arc::new(NativeRewriter {
                    inner,
                    with_runtime,
                }) as Arc<dyn Rewriter>
            })
            .collect(),
        services: regs
            .services
            .into_iter()
            .map(|inner| {
                Arc::new(NativeServiceAdapter {
                    bundle_id: bundle_id.to_string(),
                    inner,
                    with_runtime,
                }) as Arc<dyn NativeService>
            })
            .collect(),
        hooks: regs
            .hooks
            .into_iter()
            .map(|inner| {
                Arc::new(NativeHookAdapter {
                    inner,
                    with_runtime,
                }) as Arc<dyn NativeHook>
            })
            .collect(),
        api_handlers: regs
            .api_handlers
            .into_iter()
            .map(|inner| {
                Arc::new(NativeBundleApiHandlerAdapter {
                    inner,
                    with_runtime,
                }) as Arc<dyn NativeBundleApiHandler>
            })
            .collect(),
        projection_reducers: regs.projection_reducers,
        uri_schema_handlers: regs
            .uri_schema_handlers
            .into_iter()
            .map(|inner| {
                Arc::new(UriSchemaHandlerAdapter {
                    inner,
                    with_runtime,
                }) as Arc<dyn UriSchemaHandler>
            })
            .collect(),
        drivers: regs
            .drivers
            .into_iter()
            .map(|inner| {
                Arc::new(NativeDriverAdapter {
                    bundle_id: bundle_id.to_string(),
                    inner,
                    with_runtime,
                }) as Arc<dyn NativeDriver>
            })
            .collect(),
        // Protocols are called synchronously and pass through unchanged.
        providers: regs
            .providers
            .into_iter()
            .map(|entry| ProviderKindEntry {
                protocol: entry.protocol,
                auth_flow: entry.auth_flow.map(|inner| {
                    Arc::new(ProviderAuthFlowAdapter {
                        inner,
                        with_runtime,
                    }) as Arc<dyn ProviderAuthFlow>
                }),
            })
            .collect(),
        post_write_normalizers: regs
            .post_write_normalizers
            .into_iter()
            .map(|inner| {
                Arc::new(NativePostWriteNormalizerAdapter {
                    inner,
                    with_runtime,
                }) as Arc<dyn hya_tool::PostWriteNormalizer>
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Dynamic library open and ABI v2 digest check
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileFingerprint {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    /// True when the file's mtime and ctime are safely in the past (>= 1s),
    /// guaranteeing any subsequent write (atomic rename or in-place overwrite)
    /// must change at least one fingerprint field.
    fn is_racy_clean(self) -> bool {
        let now = std::time::SystemTime::now();
        let Some(modified) = self.modified else {
            return false;
        };
        if !now
            .duration_since(modified)
            .is_ok_and(|age| age >= std::time::Duration::from_secs(1))
        {
            return false;
        }
        #[cfg(unix)]
        {
            let Ok(since_epoch) = now.duration_since(std::time::UNIX_EPOCH) else {
                return false;
            };
            let Ok(ctime_secs) = u64::try_from(self.ctime) else {
                return false;
            };
            let Ok(ctime_nanos) = u32::try_from(self.ctime_nsec) else {
                return false;
            };
            let ctime_dur = std::time::Duration::new(ctime_secs, ctime_nanos);
            if since_epoch
                .checked_sub(ctime_dur)
                .is_none_or(|age| age < std::time::Duration::from_secs(1))
            {
                return false;
            }
        }
        true
    }
}

#[derive(Default)]
struct LibraryCacheV2 {
    /// Latest verified load per canonical path: `(fingerprint, racy_clean_at_load, handle)`.
    by_path: HashMap<PathBuf, (FileFingerprint, bool, usize)>,
    /// Reloaded / racy-window loads keyed by `(canonical_path, sha256_digest)`.
    by_digest: HashMap<(PathBuf, [u8; 32]), usize>,
}

impl LibraryCacheV2 {
    fn contains_handle(&self, handle: usize) -> bool {
        self.by_path.values().any(|&(_, _, h)| h == handle)
            || self.by_digest.values().any(|&h| h == handle)
    }
}

static LIBRARIES_V2: OnceLock<Mutex<LibraryCacheV2>> = OnceLock::new();
static DEADLINE_SHARED_V2: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();

#[derive(Clone, Copy)]
struct CheckedLibraryV2 {
    handle: usize,
    with_runtime: RuntimeEntry,
    share_deadline: ShareDeadlineFn,
    register: RegisterV2Fn,
}

/// Load one native ABI v2 bundle by identity using `runtime`.
///
/// # Errors
/// Returns [`AbiError`] when the library is missing, fails `hya_native_abi_v2`
/// digest verification, lacks required ABI v2 symbols, or fails registration.
pub fn load_v2(
    identity: &str,
    runtime: Arc<dyn HostRuntime>,
) -> Result<NativeRegistrations, AbiError> {
    let stem = bundle_stem(identity)?;
    let filename = format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        stem,
        std::env::consts::DLL_SUFFIX
    );

    let checked = open_discovered_v2(identity, &stem, &filename)?;
    invoke_register_v2(identity, checked, runtime)
}

/// Load one native ABI v2 bundle from an explicit shared library `path`.
///
/// # Errors
/// Returns [`AbiError`] when the path is missing, fails `hya_native_abi_v2`
/// digest verification, lacks required ABI v2 symbols, or fails registration.
pub fn load_v2_from_path(
    identity: &str,
    path: &Path,
    runtime: Arc<dyn HostRuntime>,
) -> Result<NativeRegistrations, AbiError> {
    if identity.trim().is_empty() {
        return Err(AbiError::InvalidBundleIdentity(identity.to_string()));
    }
    if !path.is_file() {
        return Err(AbiError::DisabledOrMissing {
            bundle: identity.to_string(),
            detail: format!("library does not exist at {}", path.display()),
        });
    }
    let checked = open_or_cached_v2(identity, path)?;
    invoke_register_v2(identity, checked, runtime)
}

fn bundle_stem(identity: &str) -> Result<String, AbiError> {
    let name = identity
        .strip_prefix("hya/")
        .filter(|rest| !rest.is_empty())
        .ok_or_else(|| AbiError::InvalidBundleIdentity(identity.to_string()))?;
    Ok(format!("hya_{}", name.replace('-', "_")))
}

fn open_or_cached_v2(identity: &str, path: &Path) -> Result<CheckedLibraryV2, AbiError> {
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&canonical_path).map_err(|error| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: format!("stat native library {}: {error}", canonical_path.display()),
    })?;
    let fp = FileFingerprint::from_metadata(&meta);
    let trusted_fp = fp.is_racy_clean();

    let libraries = LIBRARIES_V2.get_or_init(|| Mutex::new(LibraryCacheV2::default()));
    let previously_loaded = {
        let guard = libraries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.by_path.get(&canonical_path) {
            Some(&(cached_fp, cached_trusted, handle)) if cached_fp == fp && cached_trusted => {
                return resolve_v2_symbols(identity, handle);
            }
            Some(_) => true,
            None => false,
        }
    };

    if !previously_loaded {
        let checked = load_checked_v2(identity, &canonical_path)?;
        ensure_deadline_shared_v2(checked.handle, checked.share_deadline);
        let mut guard = libraries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .by_path
            .entry(canonical_path)
            .or_insert((fp, trusted_fp, checked.handle));
        return Ok(checked);
    }

    // A library was previously dlopen'd at this canonical path and its
    // fingerprint either changed or was inside the 1s racy window. Hash its
    // bytes and stage to a content-addressed path before dlopen so the OS
    // dynamic linker loads any updated image instead of returning the stale
    // soname/path handle.
    let bytes = std::fs::read(&canonical_path).map_err(|error| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: format!(
            "read replaced library {}: {error}",
            canonical_path.display()
        ),
    })?;
    let content_digest: [u8; 32] = Sha256::digest(&bytes).into();
    let digest_key = (canonical_path.clone(), content_digest);
    {
        let guard = libraries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&handle) = guard.by_digest.get(&digest_key) {
            return resolve_v2_symbols(identity, handle);
        }
    }
    let filename = canonical_path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("library.so");
    let staged = stage_library(&bytes, filename).map_err(|detail| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail,
    })?;
    let loaded = load_checked_v2(identity, &staged);
    remove_staged_temp(&staged);
    let checked = loaded?;
    ensure_deadline_shared_v2(checked.handle, checked.share_deadline);
    let mut guard = libraries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&existing) = guard.by_digest.get(&digest_key) {
        return resolve_v2_symbols(identity, existing);
    }
    guard.by_digest.insert(digest_key, checked.handle);
    guard
        .by_path
        .insert(canonical_path, (fp, trusted_fp, checked.handle));
    Ok(checked)
}

fn ensure_deadline_shared_v2(handle: usize, share_deadline: ShareDeadlineFn) {
    let shared = DEADLINE_SHARED_V2.get_or_init(|| Mutex::new(HashSet::new()));
    let mut set = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if set.insert(handle) {
        // SAFETY: `share_deadline` was verified by `abi_digest_v2()` and
        // `deadline_cell_v2()` points to the host's process-lifetime cell.
        unsafe { share_deadline(deadline_cell_v2()) };
    }
}

#[cfg(unix)]
fn open_discovered_v2(
    identity: &str,
    stem: &str,
    filename: &str,
) -> Result<CheckedLibraryV2, AbiError> {
    let executable = std::env::current_exe().map_err(|error| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: error.to_string(),
    })?;
    let parent = executable.parent().ok_or_else(|| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: "backend executable has no parent directory".to_string(),
    })?;
    match library_source(parent, filename, stem) {
        Some(LibrarySource::Local(libraries)) => {
            let mut failures = Vec::new();
            for library in &libraries {
                match open_or_cached_v2(identity, library) {
                    Ok(checked) => return Ok(checked),
                    Err(error) => failures.push(error),
                }
            }
            if failures.len() == 1
                && let Some(first) = failures.pop()
            {
                return Err(first);
            }
            Err(AbiError::LoadFailed {
                bundle: identity.to_string(),
                detail: failures
                    .into_iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; "),
            })
        }
        Some(LibrarySource::Package(package)) => {
            let extracted = extract_packaged_library_v2(parent, &package, identity, filename)?;
            let checked = open_or_cached_v2(identity, &extracted);
            remove_staged_temp(&extracted);
            checked
        }
        None => Err(AbiError::DisabledOrMissing {
            bundle: identity.to_string(),
            detail: format!("native bundle `{stem}` is missing near {executable:?}"),
        }),
    }
}

#[cfg(not(unix))]
fn open_discovered_v2(
    identity: &str,
    _stem: &str,
    _filename: &str,
) -> Result<CheckedLibraryV2, AbiError> {
    Err(AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: "native bundle dynamic loading requires a Unix dynamic loader".to_string(),
    })
}

#[cfg(unix)]
fn extract_packaged_library_v2(
    executable_dir: &Path,
    package: &Path,
    identity: &str,
    filename: &str,
) -> Result<PathBuf, AbiError> {
    let map_bundle_err = |detail: String| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail,
    };

    let staged;
    let catalog = match first_party_source(executable_dir, identity) {
        Some(FirstPartySource::Package(resolved)) if resolved == package => {
            first_party_bundle(identity).map_err(|error| map_bundle_err(error.to_string()))?
        }
        _ => {
            staged = load_first_party(&FirstPartySource::Package(package.to_path_buf()), identity)
                .map_err(|error| map_bundle_err(error.to_string()))?;
            &staged
        }
    };
    let [bundle] = catalog.bundles() else {
        return Err(map_bundle_err(format!(
            "{} must contain exactly one bundle",
            package.display()
        )));
    };
    let libraries = bundle
        .extensions()
        .iter()
        .filter(|resource| resource.binary_base64.is_some())
        .collect::<Vec<_>>();
    let [library] = libraries.as_slice() else {
        return Err(map_bundle_err(format!(
            "{} must contain exactly one native library",
            package.display()
        )));
    };
    let payload = library
        .source_bytes()
        .map_err(|error| map_bundle_err(error.to_string()))?;
    stage_library(&payload, filename).map_err(map_bundle_err)
}

#[cfg(unix)]
fn load_checked_v2(identity: &str, library: &Path) -> Result<CheckedLibraryV2, AbiError> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt as _;

    let path = CString::new(library.as_os_str().as_bytes()).map_err(|_| AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: "native bundle path contains a NUL byte".to_string(),
    })?;
    // SAFETY: `path` is NUL terminated; `RTLD_NOW` resolves all symbols before
    // any bundle code runs.
    let raw_handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if raw_handle.is_null() {
        // SAFETY: `dlerror` returns a process-owned NUL-terminated diagnostic.
        let detail = unsafe { libc::dlerror() };
        let detail = if detail.is_null() {
            "unknown loader failure".to_string()
        } else {
            // SAFETY: non-null `dlerror` points to its NUL-terminated message.
            unsafe { CStr::from_ptr(detail) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(AbiError::LoadFailed {
            bundle: identity.to_string(),
            detail,
        });
    }
    let handle = raw_handle as usize;

    let verify_result = (|| -> Result<CheckedLibraryV2, AbiError> {
        let abi_ptr = lookup_v2_symbol(identity, handle, SYMBOL_ABI_V2)?;
        // SAFETY: `hya_native_abi_v2` has C ABI `fn(*mut u8)` writing 32 bytes.
        let abi_fn: AbiDigestFn = unsafe { std::mem::transmute(abi_ptr) };
        let mut actual = [0_u8; 32];
        // SAFETY: `actual` is a writable 32-byte array.
        unsafe { abi_fn(actual.as_mut_ptr()) };
        if actual != abi_digest_v2() {
            return Err(AbiError::DigestMismatch {
                bundle: identity.to_string(),
            });
        }
        resolve_v2_symbols(identity, handle)
    })();

    if verify_result.is_err() {
        let already_cached = LIBRARIES_V2
            .get_or_init(|| Mutex::new(LibraryCacheV2::default()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_handle(handle);
        if !already_cached {
            // SAFETY: `raw_handle` was opened in this call and is not retained.
            unsafe { libc::dlclose(raw_handle) };
        }
    }

    verify_result
}

#[cfg(not(unix))]
fn load_checked_v2(identity: &str, _library: &Path) -> Result<CheckedLibraryV2, AbiError> {
    Err(AbiError::LoadFailed {
        bundle: identity.to_string(),
        detail: "native bundle dynamic loading requires Unix".to_string(),
    })
}

fn lookup_v2_symbol(identity: &str, handle: usize, name: &[u8]) -> Result<usize, AbiError> {
    symbol(handle, name).map_err(|_| AbiError::MissingSymbol {
        bundle: identity.to_string(),
        symbol: String::from_utf8_lossy(name)
            .trim_end_matches('\0')
            .to_string(),
    })
}

fn resolve_v2_symbols(identity: &str, handle: usize) -> Result<CheckedLibraryV2, AbiError> {
    let with_runtime_ptr = lookup_v2_symbol(identity, handle, SYMBOL_WITH_RUNTIME_V2)?;
    let share_deadline_ptr = lookup_v2_symbol(identity, handle, SYMBOL_SHARE_DEADLINE_V2)?;
    let register_ptr = lookup_v2_symbol(identity, handle, SYMBOL_REGISTER_V2)?;
    // SAFETY: every symbol was exported by a library whose `hya_native_abi_v2`
    // digest matched `abi_digest_v2()` for this build.
    let with_runtime: RuntimeEntry = unsafe { std::mem::transmute(with_runtime_ptr) };
    // SAFETY: matched lockstep ABI v2 symbol signature.
    let share_deadline: ShareDeadlineFn = unsafe { std::mem::transmute(share_deadline_ptr) };
    // SAFETY: matched lockstep ABI v2 symbol signature.
    let register: RegisterV2Fn = unsafe { std::mem::transmute(register_ptr) };
    Ok(CheckedLibraryV2 {
        handle,
        with_runtime,
        share_deadline,
        register,
    })
}

fn invoke_register_v2(
    identity: &str,
    checked: CheckedLibraryV2,
    runtime: Arc<dyn HostRuntime>,
) -> Result<NativeRegistrations, AbiError> {
    let scoped = ScopedHostRuntime::for_bundle(identity, runtime);
    let ctx = NativePluginContext::new(identity, scoped).with_host_version(hya_version::VERSION);
    let mut regs = NativeRegistrations::new();
    let mut error_out: Option<String> = None;
    // SAFETY: `checked.register` was resolved from a library whose ABI v2 digest
    // matched this host build, and `ctx`, `regs`, and `error_out` are live.
    let code = unsafe { (checked.register)(&ctx, &mut regs, &mut error_out) };
    if code != 0 {
        return Err(AbiError::RegistrationFailed {
            bundle: identity.to_string(),
            detail: error_out.unwrap_or_else(|| format!("register exited with status {code}")),
        });
    }
    if let Some(reserved) = regs
        .tools
        .iter()
        .find(|tool| hya_tool::is_reserved_kernel_tool(tool.name()))
    {
        return Err(AbiError::RegistrationFailed {
            bundle: identity.to_string(),
            detail: format!(
                "tool `{}` is permanently kernel-exclusive and cannot be registered by a bundle",
                reserved.name()
            ),
        });
    }
    Ok(wrap_registrations_with_runtime(
        identity,
        regs,
        checked.with_runtime,
    ))
}

// ---------------------------------------------------------------------------
// MinimalHostRuntime — reusable lightweight HostRuntime implementation
// ---------------------------------------------------------------------------

type BundleConfigCallback = Arc<dyn Fn(&str) -> Value + Send + Sync>;

/// Lightweight [`HostRuntime`] implementation for callers that only need
/// per-bundle configuration lookup (or no-op defaults for standalone tool
/// family / test loading).
pub struct MinimalHostRuntime {
    bundle_config: BundleConfigCallback,
}

impl MinimalHostRuntime {
    /// Create a no-op runtime whose `bundle_config` always returns `Value::Null`.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            bundle_config: Arc::new(|_| Value::Null),
        }
    }

    /// Create a runtime backed by a custom per-bundle config reader callback.
    #[must_use]
    pub fn with_bundle_config<F>(reader: F) -> Self
    where
        F: Fn(&str) -> Value + Send + Sync + 'static,
    {
        Self {
            bundle_config: Arc::new(reader),
        }
    }
}

#[async_trait]
impl hya_runtime_abi::HostSessionStore for MinimalHostRuntime {
    async fn session_exists(&self, _session: SessionId) -> Result<bool, HostError> {
        Ok(false)
    }

    async fn read_events(
        &self,
        _session: SessionId,
        _after_seq: Option<hya_proto::EventSeq>,
        _limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        Ok(Vec::new())
    }

    async fn append_events(
        &self,
        _session: SessionId,
        _claim: Option<hya_proto::ActorClaim>,
        _events: Vec<hya_proto::Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        Err(HostError::Unavailable("session store unavailable".into()))
    }

    async fn append_extension_event(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
        _claim: Option<hya_proto::ActorClaim>,
    ) -> Result<Envelope, HostError> {
        Err(HostError::Unavailable("session store unavailable".into()))
    }

    async fn read_projection(
        &self,
        _session: SessionId,
    ) -> Result<Arc<hya_proto::Projection>, HostError> {
        Err(HostError::Unavailable("session store unavailable".into()))
    }

    async fn read_extension_state(
        &self,
        _session: SessionId,
        _bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(None)
    }

    async fn session_metadata(
        &self,
        _session: SessionId,
    ) -> Result<Option<hya_runtime_abi::SessionSummaryMeta>, HostError> {
        Ok(None)
    }

    async fn list_sessions(
        &self,
        _filter: hya_runtime_abi::SessionListFilter,
    ) -> Result<Vec<hya_runtime_abi::SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl hya_runtime_abi::HostBundleStorage for MinimalHostRuntime {
    async fn get_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<Option<hya_runtime_abi::BundleStateEntry>, HostError> {
        Ok(None)
    }

    async fn put_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
        _value: Value,
        _expected_version: Option<u64>,
    ) -> Result<hya_runtime_abi::BundleStateEntry, HostError> {
        Err(HostError::Unavailable("bundle storage unavailable".into()))
    }

    async fn delete_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<bool, HostError> {
        Err(HostError::Unavailable("bundle storage unavailable".into()))
    }

    async fn list_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _prefix: Option<&str>,
    ) -> Result<Vec<hya_runtime_abi::BundleStateEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn acquire_claim(
        &self,
        _request: hya_runtime_abi::BundleClaimRequest,
    ) -> Result<hya_runtime_abi::BundleClaimLease, HostError> {
        Err(HostError::Unavailable("bundle storage unavailable".into()))
    }

    async fn renew_claim(
        &self,
        _lease: &hya_runtime_abi::BundleClaimLease,
        _ttl_millis: u64,
    ) -> Result<hya_runtime_abi::BundleClaimLease, HostError> {
        Err(HostError::Unavailable("bundle storage unavailable".into()))
    }

    async fn release_claim(
        &self,
        _lease: &hya_runtime_abi::BundleClaimLease,
    ) -> Result<(), HostError> {
        Err(HostError::Unavailable("bundle storage unavailable".into()))
    }

    async fn read_claim(
        &self,
        _bundle: &str,
        _resource_key: &str,
    ) -> Result<Option<hya_runtime_abi::BundleClaimLease>, HostError> {
        Ok(None)
    }
}

#[async_trait]
impl hya_runtime_abi::HostTurnRunner for MinimalHostRuntime {
    async fn spawn_session(
        &self,
        _request: hya_runtime_abi::TurnSpawnRequest,
    ) -> Result<SessionId, HostError> {
        Err(HostError::Unavailable("turn runner unavailable".into()))
    }

    async fn run_turn(
        &self,
        _request: hya_runtime_abi::TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<hya_runtime_abi::TurnOutcome, HostError> {
        Err(HostError::Unavailable("turn runner unavailable".into()))
    }

    async fn spawn_session_and_run(
        &self,
        _request: hya_runtime_abi::TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> Result<hya_runtime_abi::TurnOutcome, HostError> {
        Err(HostError::Unavailable("turn runner unavailable".into()))
    }

    async fn steer_turn(&self, _session: SessionId, _message: String) -> Result<(), HostError> {
        Err(HostError::Unavailable("turn runner unavailable".into()))
    }

    async fn cancel_turn(
        &self,
        _session: SessionId,
        _reason: Option<String>,
    ) -> Result<bool, HostError> {
        Err(HostError::Unavailable("turn runner unavailable".into()))
    }

    async fn turn_status(
        &self,
        _session: SessionId,
    ) -> Result<hya_runtime_abi::TurnStatus, HostError> {
        Ok(hya_runtime_abi::TurnStatus::Idle)
    }
}

#[async_trait]
impl hya_runtime_abi::HostModelCaller for MinimalHostRuntime {
    async fn complete(
        &self,
        _request: hya_runtime_abi::ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<hya_runtime_abi::ModelCallResponse, HostError> {
        Err(HostError::Unavailable("model caller unavailable".into()))
    }

    async fn stream(
        &self,
        _request: hya_runtime_abi::ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<
        tokio::sync::mpsc::Receiver<Result<hya_runtime_abi::ModelStreamChunk, HostError>>,
        HostError,
    > {
        Err(HostError::Unavailable("model caller unavailable".into()))
    }

    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[hya_proto::Message],
    ) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    async fn model_window(
        &self,
        _model: &ModelRef,
    ) -> Result<Option<hya_runtime_abi::ModelWindowInfo>, HostError> {
        Ok(None)
    }
}

#[async_trait]
impl hya_runtime_abi::HostEventBus for MinimalHostRuntime {
    fn publish(&self, _envelope: Envelope) -> Result<(), HostError> {
        Err(HostError::Unavailable("event bus unavailable".into()))
    }

    fn subscribe(&self) -> Result<tokio::sync::broadcast::Receiver<Envelope>, HostError> {
        Err(HostError::Unavailable("event bus unavailable".into()))
    }

    async fn publish_extension(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
    ) -> Result<(), HostError> {
        Err(HostError::Unavailable("event bus unavailable".into()))
    }
}

#[async_trait]
impl hya_runtime_abi::HostCatalogReader for MinimalHostRuntime {
    async fn list_agents(
        &self,
        _session: Option<SessionId>,
    ) -> Result<Vec<hya_tool::AgentDef>, HostError> {
        Ok(Vec::new())
    }

    async fn get_agent(
        &self,
        _name: &hya_proto::AgentName,
        _session: Option<SessionId>,
    ) -> Result<Option<hya_bundle::PreparedAgent>, HostError> {
        Ok(None)
    }

    async fn list_skills(
        &self,
        _session: Option<SessionId>,
    ) -> Result<Vec<hya_tool::SkillCatalogEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn list_bundles(&self) -> Result<Vec<hya_runtime_abi::BundleCatalogSummary>, HostError> {
        Ok(Vec::new())
    }

    async fn get_bundle(&self, _id: &str) -> Result<Option<hya_bundle::Bundle>, HostError> {
        Ok(None)
    }

    async fn bundle_config(&self, bundle_id: &str) -> Result<Value, HostError> {
        Ok((self.bundle_config)(bundle_id))
    }

    async fn global_config(&self) -> Result<Value, HostError> {
        Ok(Value::Null)
    }
}

#[async_trait]
impl hya_runtime_abi::HostExtensionRegistry for MinimalHostRuntime {
    async fn list_extensions(
        &self,
        _kind: Option<hya_runtime_abi::ExtensionKind>,
    ) -> Result<Vec<hya_runtime_abi::ExtensionEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn has_bundle(&self, _bundle_id: &str) -> Result<bool, HostError> {
        Ok(false)
    }

    async fn invoke_bundle_api(
        &self,
        _call: hya_runtime_abi::BundleApiInvocation,
    ) -> Result<hya_runtime_abi::BundleApiResult, HostError> {
        Err(HostError::Unavailable(
            "extension registry unavailable".into(),
        ))
    }

    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Err(HostError::Unavailable(
            "extension registry unavailable".into(),
        ))
    }
}

impl HostRuntime for MinimalHostRuntime {
    fn session_store(&self) -> &dyn hya_runtime_abi::HostSessionStore {
        self
    }

    fn bundle_storage(&self) -> &dyn hya_runtime_abi::HostBundleStorage {
        self
    }

    fn turn_runner(&self) -> &dyn hya_runtime_abi::HostTurnRunner {
        self
    }

    fn model_caller(&self) -> &dyn hya_runtime_abi::HostModelCaller {
        self
    }

    fn event_bus(&self) -> &dyn hya_runtime_abi::HostEventBus {
        self
    }

    fn catalog_reader(&self) -> &dyn hya_runtime_abi::HostCatalogReader {
        self
    }

    fn extension_registry(&self) -> &dyn hya_runtime_abi::HostExtensionRegistry {
        self
    }
}

/// Minimal [`HostRuntime`] whose capability planes return no-op / unavailable defaults.
#[must_use]
pub fn noop_host_runtime() -> Arc<dyn HostRuntime> {
    static NOOP: std::sync::OnceLock<Arc<dyn HostRuntime>> = std::sync::OnceLock::new();
    Arc::clone(NOOP.get_or_init(|| Arc::new(MinimalHostRuntime::empty())))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    unsafe extern "C" fn passthrough_runtime(
        _handle: *const libc::c_void,
        callback: unsafe extern "C" fn(*mut libc::c_void),
        state: *mut libc::c_void,
    ) {
        // SAFETY: test trampoline runs in-process on the current Tokio runtime.
        unsafe { callback(state) };
    }

    struct ForeignWritingService;

    #[async_trait]
    impl NativeService for ForeignWritingService {
        fn id(&self) -> &str {
            "foreign-writer-service"
        }

        async fn start(&self, runtime: Arc<dyn HostRuntime>) -> Result<(), HostError> {
            runtime
                .bundle_storage()
                .put_state("acme/other", "s", "k", json!(1), None)
                .await?;
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            Ok(())
        }

        async fn health(&self) -> ServiceHealth {
            ServiceHealth::healthy("ok")
        }
    }

    struct ForeignWritingDriver;

    #[async_trait]
    impl NativeDriver for ForeignWritingDriver {
        fn name(&self) -> &str {
            "foreign-writer-driver"
        }

        async fn run(
            &self,
            runtime: Arc<dyn HostRuntime>,
            _request: DriverRequest,
            _cancel: CancellationToken,
        ) -> Result<DriverReport, HostError> {
            runtime
                .bundle_storage()
                .put_state("acme/other", "s", "k", json!(1), None)
                .await?;
            Ok(DriverReport {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }

    #[tokio::test]
    async fn service_and_driver_adapters_enforce_scoped_host_runtime() {
        let mut regs = NativeRegistrations::new();
        regs.services.push(Arc::new(ForeignWritingService));
        regs.drivers.push(Arc::new(ForeignWritingDriver));
        let wrapped = wrap_registrations_with_runtime("acme/owner", regs, passthrough_runtime);
        let raw_runtime = noop_host_runtime();

        let service_err = wrapped.services[0]
            .start(Arc::clone(&raw_runtime))
            .await
            .expect_err("service adapter must block cross-bundle write");
        assert!(
            matches!(service_err, HostError::PermissionDenied(_)),
            "{service_err:?}"
        );

        let driver_err = wrapped.drivers[0]
            .run(
                raw_runtime,
                DriverRequest {
                    session: SessionId::new(),
                    agent: Some(hya_proto::AgentName::new("hya-main")),
                    model: Some(ModelRef::new("fake")),
                    workdir: PathBuf::from("."),
                    args: json!({}),
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("driver adapter must block cross-bundle write");
        assert!(
            matches!(driver_err, HostError::PermissionDenied(_)),
            "{driver_err:?}"
        );
    }
}
