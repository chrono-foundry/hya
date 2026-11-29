//! Locating, staging, and caching native bundle libraries, and the bridge
//! that polls a library's tools and rewriters inside its own Tokio runtime.
//!
//! Rust trait objects do not have a stable cross-compiler ABI. These libraries
//! are built from the same workspace and toolchain as the host; [`crate::v2`]
//! checks the ABI digest before any Rust-owned object crosses the boundary.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures::future::{AbortHandle, Abortable};
use hya_proto::ToolSchema;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use hya_context::rewrite::{RewriteCtx, Rewriter};

use hya_tool::{Tool, ToolCtx, ToolError, ToolResultPolicy};

pub(crate) type RuntimeEntry = unsafe extern "C" fn(
    *const libc::c_void,
    unsafe extern "C" fn(*mut libc::c_void),
    *mut libc::c_void,
);

type NativeFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ToolError>> + Send + 'a>>;

pub(crate) fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

enum PollOutcome<R> {
    Polled(Poll<R>),
    Panicked(String),
    NotPolled,
}

struct GenericPollState<R> {
    // The callback runs synchronously before the poll releases these values.
    future: *mut Pin<Box<dyn Future<Output = R> + Send + 'static>>,
    context: *mut Context<'static>,
    outcome: PollOutcome<R>,
}

unsafe extern "C" fn poll_generic_future<R>(state: *mut libc::c_void) {
    // SAFETY: `with_runtime_v2` invokes this callback synchronously while the
    // caller's future, context, and state are live. Their erased lifetimes are
    // never retained beyond this call.
    let state = unsafe { &mut *state.cast::<GenericPollState<R>>() };
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: the synchronous callback owns exclusive access for this poll.
        let future = unsafe { &mut *state.future };
        let context = unsafe { &mut *state.context };
        future.as_mut().poll(context)
    }));
    state.outcome = match caught {
        Ok(poll) => PollOutcome::Polled(poll),
        Err(payload) => PollOutcome::Panicked(panic_payload_message(payload)),
    };
}

/// Poll any native bundle future inside its library's Tokio runtime via one
/// shared, panic-safe FFI trampoline.
pub(crate) async fn poll_future_with_runtime<R>(
    mut future: Pin<Box<dyn Future<Output = R> + Send + '_>>,
    with_runtime: RuntimeEntry,
    handle: &tokio::runtime::Handle,
    bridge_error: impl Fn(String) -> R,
) -> R {
    std::future::poll_fn(|context| {
        let mut state = GenericPollState {
            future: (&mut future as *mut Pin<Box<dyn Future<Output = R> + Send + '_>>)
                .cast::<Pin<Box<dyn Future<Output = R> + Send + 'static>>>(),
            context: (context as *mut Context<'_>).cast::<Context<'static>>(),
            outcome: PollOutcome::NotPolled,
        };
        // SAFETY: `with_runtime` belongs to the checked lockstep library and
        // polls synchronously before these locals drop.
        unsafe {
            (with_runtime)(
                (handle as *const tokio::runtime::Handle).cast(),
                poll_generic_future::<R>,
                (&mut state as *mut GenericPollState<R>).cast(),
            );
        }
        match state.outcome {
            PollOutcome::Polled(poll) => poll,
            PollOutcome::Panicked(message) => {
                Poll::Ready(bridge_error(format!("native bundle panicked: {message}")))
            }
            PollOutcome::NotPolled => Poll::Ready(bridge_error(
                "native runtime bridge did not poll the future".to_string(),
            )),
        }
    })
    .await
}

pub(crate) struct NativeTool {
    pub(crate) inner: Arc<dyn Tool>,
    pub(crate) with_runtime: RuntimeEntry,
}

struct NativeWorkerGuard {
    abort: AbortHandle,
    cancel: CancellationToken,
    completed: bool,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for NativeWorkerGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.cancel.cancel();
        }
        self.abort.abort();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[async_trait]
impl Tool for NativeTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn schema(&self) -> ToolSchema {
        self.inner.schema()
    }

    fn result_policy(&self) -> ToolResultPolicy {
        self.inner.result_policy()
    }

    fn ends_turn(&self) -> bool {
        self.inner.ends_turn()
    }

    fn notices(&self, output: &Value) -> hya_tool::Notices {
        self.inner.notices(output)
    }

    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                poll_with_runtime(self.inner.execute(ctx, input), self.with_runtime, &handle).await
            }
            Err(_) => {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        ToolError::Other(format!("start native tool runtime: {error}"))
                    })?;
                let handle = runtime.handle().clone();
                runtime.block_on(execute_with_handle(
                    Arc::clone(&self.inner),
                    self.with_runtime,
                    ctx.clone(),
                    input,
                    handle,
                ))
            }
        }
    }
}

async fn execute_with_handle(
    inner: Arc<dyn Tool>,
    with_runtime: RuntimeEntry,
    ctx: ToolCtx,
    input: Value,
    handle: tokio::runtime::Handle,
) -> Result<Value, ToolError> {
    let (abort, registration) = AbortHandle::new_pair();
    let cancel = ctx.cancel.clone();
    let (sender, receiver) = futures::channel::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("hya-native-tool".to_string())
        .spawn(move || {
            let _host_guard = handle.enter();
            let result = futures::executor::block_on(Abortable::new(
                poll_with_runtime(inner.execute(&ctx, input), with_runtime, &handle),
                registration,
            ));
            let result = result.unwrap_or(Err(ToolError::Cancelled));
            let _ = sender.send(result);
        })?;
    let mut guard = NativeWorkerGuard {
        abort,
        cancel,
        completed: false,
        thread: Some(thread),
    };
    let result = receiver
        .await
        .map_err(|error| ToolError::Other(format!("native tool worker failed: {error}")));
    guard.completed = true;
    drop(guard);
    result?
}

async fn poll_with_runtime<T>(
    future: NativeFuture<'_, T>,
    with_runtime: RuntimeEntry,
    handle: &tokio::runtime::Handle,
) -> Result<T, ToolError> {
    poll_future_with_runtime(future, with_runtime, handle, |message| {
        Err(ToolError::Other(message))
    })
    .await
}

/// A bundle's [`Rewriter`], polled inside the bundle's Tokio runtime.
pub(crate) struct NativeRewriter {
    pub(crate) inner: Arc<dyn Rewriter>,
    pub(crate) with_runtime: RuntimeEntry,
}

#[async_trait]
impl Rewriter for NativeRewriter {
    async fn before_round(&self, cx: RewriteCtx<'_>) -> Result<bool, ToolError> {
        let handle = host_handle()?;
        poll_with_runtime(self.inner.before_round(cx), self.with_runtime, &handle).await
    }

    async fn rewrite_now(&self, cx: RewriteCtx<'_>) -> Result<bool, ToolError> {
        let handle = host_handle()?;
        poll_with_runtime(self.inner.rewrite_now(cx), self.with_runtime, &handle).await
    }
}

/// The host runtime a rewriter is polled from (the kernel loop runs in one).
fn host_handle() -> Result<tokio::runtime::Handle, ToolError> {
    tokio::runtime::Handle::try_current().map_err(|error| {
        ToolError::Other(format!("native rewriter needs a Tokio runtime: {error}"))
    })
}

#[cfg(unix)]
fn native_package_directory(parent: &std::path::Path) -> std::path::PathBuf {
    let root = match parent.file_name().and_then(std::ffi::OsStr::to_str) {
        Some("bin" | "deps") => parent.parent().unwrap_or(parent),
        _ => parent,
    };
    root.join("bundles")
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LibrarySource {
    /// Libraries left by a Cargo build, the most likely match first.
    Local(Vec<std::path::PathBuf>),
    Package(std::path::PathBuf),
}

/// Libraries Cargo built for `stem` in its per-unit build directory, newest first.
///
/// Cargo 1.100 dropped the shared `deps/` directory: each build unit writes to
/// `build/<package>/<unit>/out/`, so one package has one library per feature
/// set it was built with. An uplifted binary sits beside `build/`; a test
/// binary sits inside its own unit of it.
#[cfg(unix)]
fn build_unit_libraries(
    parent: &std::path::Path,
    filename: &str,
    stem: &str,
) -> Vec<std::path::PathBuf> {
    let package = stem.replace('_', "-");
    let units = [
        Some(parent.join("build")),
        parent.ancestors().nth(3).map(Into::into),
    ]
    .into_iter()
    .flatten()
    .filter(|build: &std::path::PathBuf| build.ends_with("build"))
    .find_map(|build| std::fs::read_dir(build.join(&package)).ok());
    let mut libraries = units
        .into_iter()
        .flatten()
        .filter_map(|unit| {
            let library = unit.ok()?.path().join("out").join(filename);
            let modified = library.metadata().ok()?.modified().ok()?;
            Some((modified, library))
        })
        .collect::<Vec<_>>();
    libraries.sort_by(|left, right| right.cmp(left));
    libraries.into_iter().map(|(_, library)| library).collect()
}

/// Environment variable listing one or more `:`-separated directories of
/// prebuilt native bundle shared libraries to search as a fallback after fresh
/// local Cargo outputs (`deps/`, `<exe-dir>/`, `build/<pkg>/*/out/`) and before
/// staged `.hyabundle` packages.
///
/// Every candidate library still passes `hya_native_abi_v2` lockstep ABI digest
/// verification during `dlopen`, so stale or mismatched libraries are rejected.
pub const PREBUILT_BUNDLES_DIR_ENV: &str = "HYA_PREBUILT_BUNDLES_DIR";

/// Search `dirs` (from [`PREBUILT_BUNDLES_DIR_ENV`]) for `filename`, accepting
/// either a flat library directory or a Cargo profile directory (`deps/` or
/// `build/<pkg>/<unit>/out/`).
#[cfg(unix)]
fn prebuilt_libraries(
    dirs: &[std::path::PathBuf],
    filename: &str,
    stem: &str,
) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in [dir.join(filename), dir.join("deps").join(filename)]
            .into_iter()
            .filter(|path| path.is_file())
            .chain(build_unit_libraries(dir, filename, stem))
        {
            if !found.contains(&candidate) {
                found.push(candidate);
            }
        }
    }
    found
}

/// Choose the lockstep library to load for one bundle.
///
/// A Cargo build leaves the library it just linked in `deps/` or in a build
/// unit (and may uplift a copy beside the executable). That library matches
/// the running host, while a package staged under `bundles/` can be stale and
/// is costly to verify in unoptimized builds. When no fresh local library is
/// present, [`PREBUILT_BUNDLES_DIR_ENV`] (one or more `:`-separated
/// directories) is searched next; `dlopen` still verifies the lockstep ABI
/// digest. Installed layouts carry no adjacent library, so they load the
/// verified package beside `bin/`.
#[cfg(unix)]
pub(crate) fn library_source(
    parent: &std::path::Path,
    filename: &str,
    stem: &str,
) -> Option<LibrarySource> {
    let prebuilt_dirs = std::env::var_os(PREBUILT_BUNDLES_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .unwrap_or_default();
    library_source_with_prebuilt(parent, filename, stem, &prebuilt_dirs)
}

#[cfg(unix)]
fn library_source_with_prebuilt(
    parent: &std::path::Path,
    filename: &str,
    stem: &str,
    prebuilt_dirs: &[std::path::PathBuf],
) -> Option<LibrarySource> {
    let mut local = [parent.join("deps").join(filename), parent.join(filename)]
        .into_iter()
        .filter(|path| path.is_file())
        .take(1)
        .collect::<Vec<_>>();
    local.extend(build_unit_libraries(parent, filename, stem));
    if !local.is_empty() {
        return Some(LibrarySource::Local(local));
    }
    let prebuilt = prebuilt_libraries(prebuilt_dirs, filename, stem);
    if !prebuilt.is_empty() {
        return Some(LibrarySource::Local(prebuilt));
    }
    let package =
        native_package_directory(parent).join(format!("{}.hyabundle", stem.replace('_', "-")));
    package.is_file().then_some(LibrarySource::Package(package))
}

const STAGED_TEMP_PREFIX: &str = "hya-native-tool-";

/// Write verified library bytes where `dlopen` can load them: the private
/// native cache, else a private per-process directory.
#[cfg(unix)]
pub(crate) fn stage_library(payload: &[u8], filename: &str) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt as _;
    // Keep a verified immutable inode across daemon starts. Recreating and
    // unlinking it forces the OS to revalidate the dynamic image every time.
    if let Some(root) = native_cache_root()
        && let Ok(path) = cache_library(&root, payload, filename)
    {
        return Ok(path);
    }
    let digest = Sha256::digest(payload);
    let prefix = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let directory = std::env::temp_dir().join(format!(
        "{STAGED_TEMP_PREFIX}{}-{prefix}",
        std::process::id()
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|error| format!("create private native tool directory: {error}"))?;
    let path = directory.join(filename);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            file.write_all(payload).map_err(|error| error.to_string())?;
            file.sync_all().map_err(|error| error.to_string())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::read(&path).map_err(|error| error.to_string())? != payload {
                return Err(format!(
                    "native tool library cache collision at {}",
                    path.display()
                ));
            }
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(path)
}

/// Remove a library [`stage_library`] wrote to a private temporary directory,
/// once it is loaded; a library in the native cache stays.
pub(crate) fn remove_staged_temp(staged: &std::path::Path) {
    if let Some(directory) = staged.parent().filter(|directory| {
        directory
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.starts_with(STAGED_TEMP_PREFIX))
    }) {
        let _ = std::fs::remove_file(staged);
        let _ = std::fs::remove_dir(directory);
    }
}

#[cfg(not(unix))]
pub(crate) fn stage_library(_payload: &[u8], filename: &str) -> Result<std::path::PathBuf, String> {
    Err(format!(
        "loading native library `{filename}` requires a Unix dynamic loader"
    ))
}

#[cfg(unix)]
pub(crate) fn native_cache_root() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .map(|home| std::path::PathBuf::from(home).join(".cache"))
        })
        .map(|root| root.join("hya/native-tools"))
}

/// Cache only bytes already validated against the trusted package; a cache hit
/// is compared in full before dlopen. Cache failures use private extraction.
#[cfg(unix)]
pub(crate) fn cache_library(
    root: &std::path::Path,
    payload: &[u8],
    filename: &str,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let digest = Sha256::digest(payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let directory = root.join(digest);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let metadata = std::fs::symlink_metadata(&directory)?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "native cache directory is not private",
        ));
    }
    let path = directory.join(filename);
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o022 == 0
        && std::fs::read(&path)? == payload
    {
        return Ok(path);
    }
    let pending = directory.join(format!(
        ".{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        file.write_all(payload)?;
        drop(file);
        std::fs::rename(&pending, &path)?;
        Ok(path)
    })();
    let _ = std::fs::remove_file(pending);
    result
}

#[cfg(unix)]
pub(crate) fn symbol(handle: usize, name: &[u8]) -> Result<usize, String> {
    // SAFETY: `handle` stays open for the process (the v2 loader retains it), and `name` is a static,
    // NUL-terminated symbol name supplied by this module.
    let pointer = unsafe { libc::dlsym(handle as *mut libc::c_void, name.as_ptr().cast()) };
    if pointer.is_null() {
        return Err(format!(
            "native tool bundle missing symbol {}",
            String::from_utf8_lossy(name)
        ));
    }
    Ok(pointer as usize)
}

#[cfg(not(unix))]
fn symbol(_handle: usize, _name: &[u8]) -> Result<usize, String> {
    Err("native tool bundle symbol lookup requires Unix".to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    #[test]
    fn verified_native_cache_reuses_inode_and_repairs_corruption() -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let root =
            std::env::temp_dir().join(format!("hya-native-cache-test-{}", std::process::id()));
        let payload = b"verified package library";
        let path = super::cache_library(&root, payload, "library.so")?;
        let inode = std::fs::metadata(&path)?.ino();
        assert_eq!(super::cache_library(&root, payload, "library.so")?, path);
        assert_eq!(
            std::fs::metadata(&path)?.ino(),
            inode,
            "reuse the validated inode"
        );
        std::fs::write(&path, b"corrupt")?;
        assert_eq!(super::cache_library(&root, payload, "library.so")?, path);
        assert_eq!(std::fs::read(&path)?, payload);
        let outside = root.join("outside");
        std::fs::write(&outside, b"do not overwrite")?;
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&outside, &path)?;
        super::cache_library(&root, payload, "library.so")?;
        assert_eq!(std::fs::read(&path)?, payload);
        assert_eq!(std::fs::read(&outside)?, b"do not overwrite");
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn native_cache_rejects_shared_directory() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!(
            "hya-native-cache-permissions-{}",
            std::process::id()
        ));
        let path = super::cache_library(&root, b"library", "library.so")?;
        let directory = path
            .parent()
            .ok_or_else(|| std::io::Error::other("no parent"))?;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o777))?;
        assert!(super::cache_library(&root, b"library", "library.so").is_err());
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn native_package_directory_matches_backend_and_test_layouts() {
        assert_eq!(
            super::native_package_directory(Path::new("/tmp/target/debug")),
            Path::new("/tmp/target/debug/bundles")
        );
        assert_eq!(
            super::native_package_directory(Path::new("/tmp/target/debug/deps")),
            Path::new("/tmp/target/debug/bundles")
        );
        assert_eq!(
            super::native_package_directory(Path::new("/tmp/release/bin")),
            Path::new("/tmp/release/bundles")
        );
    }

    #[test]
    fn cargo_build_layout_prefers_fresh_library_over_staged_package() -> std::io::Result<()> {
        let root =
            std::env::temp_dir().join(format!("hya-native-library-select-{}", std::process::id()));
        let debug = root.join("target/debug");
        let bundles = debug.join("bundles");
        std::fs::create_dir_all(debug.join("deps"))?;
        std::fs::create_dir_all(&bundles)?;
        let fresh = debug.join("deps/libhya_demo_tools.so");
        std::fs::write(&fresh, b"fresh")?;
        std::fs::write(debug.join("libhya_demo_tools.so"), b"uplifted")?;
        std::fs::write(bundles.join("hya-demo-tools.hyabundle"), b"staged")?;

        for parent in [debug.clone(), debug.join("deps")] {
            assert_eq!(
                super::library_source(&parent, "libhya_demo_tools.so", "hya_demo_tools"),
                Some(super::LibrarySource::Local(vec![fresh.clone()])),
                "{}",
                parent.display()
            );
        }

        let installed = root.join("release");
        std::fs::create_dir_all(installed.join("bin"))?;
        std::fs::create_dir_all(installed.join("bundles"))?;
        let package = installed.join("bundles/hya-demo-tools.hyabundle");
        std::fs::write(&package, b"package")?;
        assert_eq!(
            super::library_source(
                &installed.join("bin"),
                "libhya_demo_tools.so",
                "hya_demo_tools"
            ),
            Some(super::LibrarySource::Package(package))
        );
        assert_eq!(
            super::library_source(&root, "libhya_demo_tools.so", "hya_demo_tools"),
            None
        );
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn cargo_build_units_are_found_from_binaries_and_tests_newest_first() -> std::io::Result<()> {
        let root =
            std::env::temp_dir().join(format!("hya-native-library-units-{}", std::process::id()));
        let debug = root.join("target/debug");
        let unit = |name: &str, age: u64| -> std::io::Result<std::path::PathBuf> {
            let out = debug.join("build/hya-demo-tools").join(name).join("out");
            std::fs::create_dir_all(&out)?;
            let library = out.join("libhya_demo_tools.so");
            std::fs::File::create(&library)?
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age))?;
            Ok(library)
        };
        let old = unit("1111", 60)?;
        let new = unit("2222", 0)?;
        let test_binary = debug.join("build/hya-demo/3333/out");
        std::fs::create_dir_all(&test_binary)?;

        for parent in [debug.clone(), test_binary] {
            assert_eq!(
                super::library_source(&parent, "libhya_demo_tools.so", "hya_demo_tools"),
                Some(super::LibrarySource::Local(vec![new.clone(), old.clone()])),
                "{}",
                parent.display()
            );
        }
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn prebuilt_bundles_dir_falls_back_after_local_and_before_staged_package() -> std::io::Result<()>
    {
        let root = std::env::temp_dir().join(format!(
            "hya-native-library-prebuilt-{}",
            std::process::id()
        ));
        let debug = root.join("target/debug");
        let bundles = debug.join("bundles");
        let prebuilt_first = root.join("prebuilt-1");
        let prebuilt_second = root.join("prebuilt-2/deps");
        std::fs::create_dir_all(debug.join("deps"))?;
        std::fs::create_dir_all(&bundles)?;
        std::fs::create_dir_all(&prebuilt_first)?;
        std::fs::create_dir_all(&prebuilt_second)?;

        let staged = bundles.join("hya-demo-tools.hyabundle");
        std::fs::write(&staged, b"staged")?;
        let prebuilt_a = prebuilt_first.join("libhya_demo_tools.so");
        let prebuilt_b = prebuilt_second.join("libhya_demo_tools.so");
        std::fs::write(&prebuilt_a, b"prebuilt-a")?;
        std::fs::write(&prebuilt_b, b"prebuilt-b")?;

        // No fresh local build: falls back to prebuilt directories in order,
        // taking precedence over the staged `.hyabundle` package.
        let dirs = vec![prebuilt_first.clone(), root.join("prebuilt-2")];
        assert_eq!(
            super::library_source_with_prebuilt(
                &debug,
                "libhya_demo_tools.so",
                "hya_demo_tools",
                &dirs,
            ),
            Some(super::LibrarySource::Local(vec![
                prebuilt_a.clone(),
                prebuilt_b.clone(),
            ]))
        );

        // When only the second directory has the library, it is still found
        // (including Cargo `deps/` layout inside the prebuilt dir).
        std::fs::remove_file(&prebuilt_a)?;
        assert_eq!(
            super::library_source_with_prebuilt(
                &debug,
                "libhya_demo_tools.so",
                "hya_demo_tools",
                &dirs,
            ),
            Some(super::LibrarySource::Local(vec![prebuilt_b]))
        );

        // Fresh local Cargo build always wins over prebuilt fallback.
        let fresh = debug.join("deps/libhya_demo_tools.so");
        std::fs::write(&fresh, b"fresh")?;
        assert_eq!(
            super::library_source_with_prebuilt(
                &debug,
                "libhya_demo_tools.so",
                "hya_demo_tools",
                &dirs,
            ),
            Some(super::LibrarySource::Local(vec![fresh]))
        );

        // Without local or prebuilt libraries, falls back to staged package.
        let empty = root.join("prebuilt-empty");
        std::fs::create_dir_all(&empty)?;
        std::fs::remove_file(debug.join("deps/libhya_demo_tools.so"))?;
        assert_eq!(
            super::library_source_with_prebuilt(
                &debug,
                "libhya_demo_tools.so",
                "hya_demo_tools",
                &[empty],
            ),
            Some(super::LibrarySource::Package(staged))
        );

        std::fs::remove_dir_all(root)
    }
}
