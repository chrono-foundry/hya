use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_void};
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use hya_native_v3_wire::{
    dispatch,
    panic::contain,
    rpc::{Packet, WireMessage},
    wire,
};
use sha2::{Digest as _, Sha256};

use super::control;
use super::generation::{Anchor, Lifecycle, report_panic};
use super::rpc::{HostRpc, Reply, next_call_id};
use super::{LoadedV3, V3Failure, ffi};
use wire::handshake::{
    DescribeResponse, InterfaceGrant, NegotiateRequest, UnavailableInterface, UnavailableReason,
};

static LIBRARIES_V3: OnceLock<Mutex<HashMap<[u8; 32], usize>>> = OnceLock::new();
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn parse_sha256_hex(hex: &str) -> Result<[u8; 32], V3Failure> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(V3Failure::Library(format!(
            "invalid library SHA-256 hex length ({})",
            bytes.len()
        )));
    }
    let mut out = [0u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (index, pair) in pairs.iter().enumerate() {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out[index] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8, V3Failure> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(V3Failure::Library(
            "invalid hex character in library SHA-256".into(),
        )),
    }
}

pub(super) fn cached_handle(digest: [u8; 32]) -> Option<usize> {
    let libraries = LIBRARIES_V3
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    libraries.get(&digest).copied()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_from_handle(
    handle: usize,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    metadata: Option<&hya_bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let symbol = crate::library::symbol(handle, b"hya_v3_entry\0").map_err(V3Failure::Library)?;
    // SAFETY: v3 libraries export this symbol with the EntryFn signature.
    let entry = unsafe { std::mem::transmute::<usize, ffi::EntryFn>(symbol) };
    load_entry(
        entry,
        bundle_id,
        version,
        providers,
        rpc,
        BOOTSTRAP_TIMEOUT,
        metadata,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_from_path(
    library_path: &std::path::Path,
    expected_sha256: &str,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    metadata: Option<&hya_bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let digest = parse_sha256_hex(expected_sha256)?;
    let handle = if let Some(handle) = cached_handle(digest) {
        handle
    } else {
        crate::library::verify_private_library_path(library_path, None)
            .map_err(|error| V3Failure::Library(format!("{}: {error}", library_path.display())))?;
        dlopen_and_pin(library_path, digest)?
    };
    load_from_handle(handle, bundle_id, version, providers, rpc, metadata)
}

pub(super) fn load(
    payload: &[u8],
    expected_sha256: &str,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    metadata: Option<&hya_bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let digest: [u8; 32] = Sha256::digest(payload).into();
    let actual = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if !expected_sha256.eq_ignore_ascii_case(&actual) {
        return Err(V3Failure::Sha256 {
            expected: expected_sha256.to_owned(),
            actual,
        });
    }
    let handle = pinned_library_with_hex(payload, digest, &actual)?;
    load_from_handle(handle, bundle_id, version, providers, rpc, metadata)
}

#[cfg(test)]
fn pinned_library(payload: &[u8], digest: [u8; 32]) -> Result<usize, V3Failure> {
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    pinned_library_with_hex(payload, digest, &hex)
}

fn pinned_library_with_hex(
    payload: &[u8],
    digest: [u8; 32],
    digest_hex: &str,
) -> Result<usize, V3Failure> {
    if let Some(handle) = cached_handle(digest) {
        return Ok(handle);
    }
    let staged = crate::library::stage_library_with_digest(
        payload,
        digest_hex,
        &format!("libhya-native-v3.{}", std::env::consts::DLL_EXTENSION),
    )
    .map_err(V3Failure::Library)?;
    let result = dlopen_and_pin(&staged, digest);
    crate::library::remove_staged_temp(&staged);
    result
}

fn dlopen_and_pin(staged: &std::path::Path, digest: [u8; 32]) -> Result<usize, V3Failure> {
    if let Some(handle) = cached_handle(digest) {
        return Ok(handle);
    }
    let path = CString::new(staged.as_os_str().as_encoded_bytes())
        .map_err(|error| V3Failure::Library(error.to_string()))?;
    // SAFETY: the path is a NUL-terminated name for the staged, verified image.
    // RTLD_LAZY defers PLT symbol resolution until first call, avoiding eager
    // relocation of unused symbols across every bundle at startup.
    let handle = unsafe {
        libc::dlopen(
            path.as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
        )
    };
    if handle.is_null() {
        // SAFETY: dlerror returns the thread's last loader error, valid until
        // another loader call on this thread.
        let error = unsafe { libc::dlerror() };
        let detail = if error.is_null() {
            "unknown dynamic loader error".into()
        } else {
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(V3Failure::Library(format!(
            "dlopen {}: {detail}",
            staged.display()
        )));
    }
    // Keep the mapping even if symbol lookup or negotiation later fails.
    let mut libraries = LIBRARIES_V3
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let pinned = *libraries.entry(digest).or_insert(handle as usize);
    Ok(pinned)
}

fn load_entry(
    entry: ffi::EntryFn,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    timeout: Duration,
    metadata: Option<&hya_bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let (anchor, inbound, generation) = Anchor::open(bundle_id, host_log)?;
    let mut interfaces = rpc.interfaces;
    interfaces.retain(|(_, id, _)| {
        !control::INTERFACES
            .iter()
            .any(|(_, builtin, _)| id == builtin)
    });
    interfaces.extend(control::INTERFACES);
    // SAFETY: the lease keeps the native table live, even on handshake failure.
    let mut quiesced = false;
    let negotiated = unsafe {
        handshake(
            entry,
            &anchor.get().table,
            size_of::<ffi::HostTable>(),
            bundle_id,
            version,
            providers,
            timeout,
            &interfaces,
            &mut quiesced,
            &anchor.get().conduits,
            metadata,
        )
    };
    let negotiated = match negotiated {
        Ok(negotiated) => negotiated,
        Err(failure) => {
            if quiesced {
                anchor.reclaim();
            }
            return Err(failure);
        }
    };
    let Negotiated {
        table,
        call,
        description,
        registrations,
        request,
    } = negotiated;
    anchor.get().conduits.activate(table, &inbound.runtime);
    anchor.get().allocating.store(true, Ordering::Release);
    let lifecycle = Lifecycle::new(
        anchor,
        Arc::clone(&inbound),
        table,
        call,
        generation,
        &registrations,
        &request,
    );
    inbound.attach_peer(lifecycle.reverse_peer(&registrations));
    inbound.activate(
        Some(Arc::new({
            let controls = Arc::clone(&inbound.controls);
            move |call, payload| {
                let controls = Arc::clone(&controls);
                let dispatch = rpc.dispatch.clone();
                Box::pin(async move {
                    match call.options.interface_id {
                        dispatch::INTERFACE_DEADLINE_SERVICE
                        | dispatch::INTERFACE_BACKGROUND_JOBS => {
                            controls.dispatch(call, &payload.message).await
                        }
                        _ => match dispatch {
                            Some(dispatch) => dispatch(call, payload).await,
                            None => Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]),
                        },
                    }
                })
            }
        })),
        request
            .granted
            .iter()
            .map(|grant| grant.interface_id)
            .collect(),
        request.encodings.clone(),
    );
    Ok(LoadedV3 {
        description,
        encoding: request.encoding(),
        registrations,
        conduits: request.conduits,
        grants: request.granted,
        lifecycle,
    })
}

unsafe extern "C" fn host_log(
    ctx: *mut c_void,
    level: u32,
    target: ffi::Bytes,
    message: ffi::Bytes,
    fields: ffi::Bytes,
) {
    // SAFETY: the native table retains its anchor until quiescence.
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    let bundle_id = anchor.bundle_id.as_str();
    if let Err(message) = contain(bundle_id, || {
        // SAFETY: the caller lends these slices for the duration of this callback.
        let (Some(target), Some(message), Some(fields)) = (
            unsafe { borrowed(target, |s| String::from_utf8_lossy(s).into_owned()) },
            unsafe { borrowed(message, |s| String::from_utf8_lossy(s).into_owned()) },
            unsafe { borrowed(fields, |s| String::from_utf8_lossy(s).into_owned()) },
        ) else {
            return;
        };
        let bundle_id = bundle_id.to_owned();
        anchor.runtime.spawn_blocking(move || {
            if let Err(message) = contain(&bundle_id, || {
                macro_rules! log {
                    ($level:ident) => {
                        tracing::event!(
                            tracing::Level::$level,
                            bundle_id = bundle_id.as_str(),
                            native_target = target,
                            fields_json = fields,
                            "{message}"
                        )
                    };
                }
                match level {
                    ffi::LOG_TRACE => log!(TRACE),
                    ffi::LOG_DEBUG => log!(DEBUG),
                    ffi::LOG_INFO => log!(INFO),
                    ffi::LOG_WARN => log!(WARN),
                    ffi::LOG_ERROR => log!(ERROR),
                    _ => {}
                }
            }) {
                report_panic(&bundle_id, &message);
            }
        });
    }) {
        report_panic(bundle_id, &message);
    }
}

fn table_size(
    table: &'static str,
    actual: u32,
    minimum: usize,
    capacity: usize,
) -> Result<(), V3Failure> {
    let actual = actual as usize;
    if (minimum..=capacity).contains(&actual) {
        Ok(())
    } else {
        Err(V3Failure::TableSize {
            table,
            actual,
            minimum,
            capacity,
        })
    }
}

unsafe fn enter(
    entry: ffi::EntryFn,
    host: *const ffi::HostTable,
    host_capacity: usize,
    output: *mut ffi::BundleTable,
    capacity: usize,
) -> Result<ffi::BundleTable, V3Failure> {
    // SAFETY: host points to a live table prefix in a host-owned allocation.
    let (major, size) = unsafe { ((*host).abi_major, (*host).struct_size) };
    table_size("host", size, ffi::HOST_TABLE_V3_0_SIZE, host_capacity)?;
    if major != ffi::ABI_MAJOR {
        return Err(V3Failure::Major {
            table: "host",
            actual: major,
        });
    }
    // SAFETY: both pointers cover the advertised prefix and entry is ABI v3.
    let code = unsafe { entry(host, output) };
    if code != ffi::STATUS_OK {
        return Err(V3Failure::Status {
            method: "hya_v3_entry",
            code,
            message: String::new(),
        });
    }
    // SAFETY: output has a fully initialized v3.0 prefix.
    let mut table = unsafe { output.read() };
    if table.abi_major != ffi::ABI_MAJOR {
        return Err(V3Failure::Major {
            table: "bundle",
            actual: table.abi_major,
        });
    }
    table_size(
        "bundle",
        table.struct_size,
        ffi::BUNDLE_TABLE_V3_0_SIZE,
        capacity,
    )?;
    // Ignore tail fields even if a peer accidentally wrote past its prefix.
    macro_rules! optional {
        ($field:ident, $kind:ty) => {
            if (table.struct_size as usize)
                < std::mem::offset_of!(ffi::BundleTable, $field) + size_of::<Option<$kind>>()
            {
                table.$field = None;
            }
        };
    }
    optional!(grant, ffi::GrantFn);
    optional!(release_handles, ffi::ReleaseHandlesFn);
    optional!(finish, ffi::FinishFn);
    optional!(invoke, ffi::InvokeFn);
    optional!(cancel_call, ffi::CancelCallFn);
    Ok(table)
}

#[derive(Debug)]
struct Negotiated {
    table: ffi::BundleTable,
    call: ffi::CallFn,
    description: DescribeResponse,
    registrations: Vec<(u32, u64)>,
    request: NegotiateRequest,
}

#[allow(clippy::too_many_arguments)]
unsafe fn handshake(
    entry: ffi::EntryFn,
    host: *const ffi::HostTable,
    host_capacity: usize,
    bundle_id: &str,
    version: &str,
    providers: bool,
    timeout: Duration,
    host_interfaces: &[(&str, u32, u32)],
    quiesced: &mut bool,
    conduits: &super::conduit::Conduits,
    metadata: Option<&hya_bundle::NativeV3Metadata>,
) -> Result<Negotiated, V3Failure> {
    let mut output = ffi::BundleTable {
        abi_major: 0,
        struct_size: size_of::<ffi::BundleTable>() as u32,
        ctx: ptr::null_mut(),
        bootstrap_encoding: 0,
        call: None,
        cancel: None,
        conduit_notify: None,
        grant: None,
        release_handles: None,
        finish: None,
        invoke: None,
        cancel_call: None,
    };
    // SAFETY: the caller supplies a live host allocation and entry point.
    // The bundle output allocation is initialized and advertised in full.
    let table = unsafe {
        enter(
            entry,
            host,
            host_capacity,
            &raw mut output,
            size_of::<ffi::BundleTable>(),
        )?
    };
    let result = (|| {
        let call = table
            .call
            .ok_or_else(|| manifest("Describe", "bundle call function is null"))?;
        let bootstrap = wire::Encoding::try_from(table.bootstrap_encoding as i32)
            .ok()
            .filter(|encoding| ENCODINGS.contains(encoding))
            .ok_or_else(|| {
                manifest(
                    "Describe",
                    format!("unknown bootstrap encoding {}", table.bootstrap_encoding),
                )
            })?;
        let describe: DescribeResponse = exchange(
            &table,
            call,
            bootstrap,
            dispatch::HANDSHAKE_DESCRIBE,
            "Describe",
            bundle_id,
            &wire::Empty {},
            timeout,
        )?;
        if describe.bundle_id != bundle_id || describe.bundle_version != version {
            return Err(manifest(
                "Describe",
                format!(
                    "expected {bundle_id}@{version}, got {}@{}",
                    describe.bundle_id, describe.bundle_version
                ),
            ));
        }
        let empty = hya_bundle::NativeV3Metadata::default();
        let metadata = metadata.unwrap_or(&empty);
        for (declared, described) in [
            (&metadata.required_interfaces, &describe.requires),
            (&metadata.optional_interfaces, &describe.optional),
        ] {
            if declared.len() != described.len()
                || declared.iter().any(|entry| {
                    dispatch::INTERFACES
                        .iter()
                        .find(|(_, id)| *id == entry.interface_id)
                        .is_some_and(|(name, _)| {
                            !described.iter().any(|item| {
                                item.interface == *name && item.min_revision == entry.min_revision
                            })
                        })
                })
            {
                return Err(manifest(
                    "Describe",
                    "interface requirements differ from bundle.yaml",
                ));
            }
        }
        let mut request = negotiate(&describe, host_interfaces)?;
        if let Some(encoding) = metadata.encoding {
            let encoding = match encoding {
                hya_bundle::NativeV3Encoding::Protobuf => wire::Encoding::Protobuf,
                hya_bundle::NativeV3Encoding::Protojson => wire::Encoding::Protojson,
            } as i32;
            if !request.encodings.contains(&encoding) {
                return Err(manifest(
                    "Describe",
                    "bundle does not offer its declared encoding",
                ));
            }
            request.encoding = encoding;
        }
        let mut names = HashSet::new();
        for declaration in &describe.conduits {
            if declaration.message_type != "hya.native.v3.stream.HookObservation" {
                continue;
            }
            let invalid = || {
                manifest(
                    "Describe",
                    format!("invalid hook conduit {:?}", declaration.name),
                )
            };
            let session_byte_cap = declaration.session_byte_cap;
            if table.conduit_notify.is_none()
                || declaration.name.is_empty()
                || !names.insert(&declaration.name)
                || declaration.direction != wire::Direction::HostToBundle as i32
                || !matches!(
                    declaration.class(),
                    wire::DeliveryClass::LosslessOrdered | wire::DeliveryClass::Conflatable
                )
                || declaration.filter.is_some()
                || !(1024..=16 * 1024 * 1024).contains(&session_byte_cap)
            {
                return Err(invalid());
            }
            let global_byte_cap = session_byte_cap * 16;
            let id = conduits
                .reserve(ffi::ConduitConfig {
                    struct_size: size_of::<ffi::ConduitConfig>() as u32,
                    direction: ffi::HOST_TO_BUNDLE,
                    delivery_class: declaration.class as u32,
                    record_kind: 1,
                    session_byte_cap,
                    global_byte_cap,
                    session_record_cap: 256,
                    global_record_cap: 4096,
                })
                .map_err(|_| invalid())?;
            request.conduits.push(wire::handshake::ConduitGrant {
                name: declaration.name.clone(),
                conduit: Some(wire::ConduitRef {
                    id,
                    conduit_cap: global_byte_cap,
                    max_record_bytes: session_byte_cap
                        - size_of::<ffi::ConduitRecordHeader>() as u64,
                }),
            });
        }
        let registrations = registrations(&describe, providers)?;
        let _: wire::Empty = exchange(
            &table,
            call,
            bootstrap,
            dispatch::HANDSHAKE_NEGOTIATE,
            "Negotiate",
            bundle_id,
            &request,
            timeout,
        )?;
        Ok(Negotiated {
            table,
            call,
            description: describe,
            registrations,
            request,
        })
    })();
    if result
        .as_ref()
        .is_err_and(|failure| !matches!(failure, V3Failure::Timeout { .. }))
        && let Some(finish) = table.finish
    {
        // Bootstrap itself is synchronous, but a bundle may join its own
        // runtime in finish. Run that join outside the caller's runtime.
        let ctx = table.ctx as usize;
        *quiesced = std::thread::Builder::new()
            .spawn(move || unsafe { finish(ctx as *mut c_void) })
            .ok()
            .and_then(|thread| thread.join().ok())
            == Some(ffi::STATUS_OK);
    }
    result
}

const ENCODINGS: [wire::Encoding; 2] = [wire::Encoding::Protobuf, wire::Encoding::Protojson];

pub(super) fn negotiate(
    describe: &DescribeResponse,
    host_interfaces: &[(&str, u32, u32)],
) -> Result<NegotiateRequest, V3Failure> {
    let encodings: Vec<_> = ENCODINGS
        .iter()
        .filter(|encoding| describe.encodings.contains(&(**encoding as i32)))
        .map(|encoding| *encoding as i32)
        .collect();
    let encoding = encodings
        .first()
        .copied()
        .ok_or_else(|| manifest("Describe", "no shared encoding"))?;
    let mut request = NegotiateRequest {
        host_version: hya_version::VERSION.into(),
        encoding,
        encodings,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    for (required, requirement) in describe
        .requires
        .iter()
        .map(|item| (true, item))
        .chain(describe.optional.iter().map(|item| (false, item)))
    {
        let name = requirement.interface.as_str();
        if name.trim().is_empty() || requirement.min_revision == 0 || !seen.insert(name) {
            return Err(manifest(
                "Describe",
                format!("invalid or repeated requirement for {name:?}"),
            ));
        }
        let offer = host_interfaces
            .iter()
            .find_map(|&(interface, id, revision)| (interface == name).then_some((id, revision)));
        match offer {
            Some((id, revision)) if revision >= requirement.min_revision => {
                request.granted.push(InterfaceGrant {
                    interface: name.into(),
                    interface_id: id,
                    revision,
                });
            }
            _ if required => {
                return Err(V3Failure::RequiredInterface {
                    interface: name.into(),
                    required: requirement.min_revision,
                    available: offer.map(|(_, revision)| revision),
                    min_host_release: requirement.min_host_release.clone().unwrap_or_else(|| {
                        "unknown (this host does not offer the required revision)".into()
                    }),
                });
            }
            _ => request.unavailable.push(UnavailableInterface {
                interface: name.into(),
                reason: if offer.is_some() {
                    UnavailableReason::RevisionTooLow
                } else {
                    UnavailableReason::NotOffered
                } as i32,
                host_revision: offer.map_or(0, |(_, revision)| revision),
            }),
        }
    }
    Ok(request)
}

fn registrations(
    describe: &DescribeResponse,
    providers: bool,
) -> Result<Vec<(u32, u64)>, V3Failure> {
    use wire::handshake::registration::Descriptor;
    let mut pairs = Vec::new();
    let mut seen = HashSet::new();
    for export in &describe.exports {
        let known = dispatch::INTERFACES
            .iter()
            .find(|(name, _)| *name == export.interface)
            .map_or(0, |(_, id)| *id);
        let id = registration_id(export.interface_id, known)?;
        if export.interface.trim().is_empty()
            || export.revision == 0
            || export.handle == 0
            || !seen.insert((id, export.handle))
        {
            return Err(manifest(
                "Describe",
                format!("invalid or repeated export for {:?}", export.interface),
            ));
        }
        pairs.push((id, export.handle));
    }
    let mut described = HashSet::new();
    for entry in &describe.registrations {
        let known = match entry.descriptor {
            Some(Descriptor::Hook(_)) => dispatch::INTERFACE_HOOK,
            Some(Descriptor::Api(_)) => dispatch::INTERFACE_BUNDLE_API,
            Some(Descriptor::Uri(_)) => dispatch::INTERFACE_URI_HANDLER,
            Some(Descriptor::Reducer(_)) => dispatch::INTERFACE_REDUCER,
            Some(Descriptor::Tool(_)) => dispatch::INTERFACE_TOOL,
            Some(Descriptor::Protocol(_)) => dispatch::INTERFACE_PROTOCOL,
            Some(Descriptor::Oauth(_)) => dispatch::INTERFACE_OAUTH,
            None => 0,
        };
        let id = registration_id(entry.interface_id, known)?;
        let pair = (id, entry.handle);
        if entry.handle == 0 || !described.insert(pair) {
            return Err(manifest(
                "Describe",
                format!("invalid or repeated registration {pair:?}"),
            ));
        }
        if seen.insert(pair) {
            pairs.push(pair);
        }
    }
    if !providers
        && pairs.iter().any(|(id, _)| {
            matches!(
                *id,
                dispatch::INTERFACE_PROTOCOL | dispatch::INTERFACE_OAUTH
            )
        })
    {
        return Err(manifest(
            "Describe",
            "bundle registers providers without the providers capability",
        ));
    }
    Ok(pairs)
}

fn registration_id(id: u32, known: u32) -> Result<u32, V3Failure> {
    match (id, known) {
        (0, 0) => Err(manifest("Describe", "registration has no interface ID")),
        (0, known) => Ok(known),
        (id, known) if known != 0 && id != known => Err(manifest(
            "Describe",
            format!("registration interface ID {id} disagrees with descriptor ID {known}"),
        )),
        (id, _) => Ok(id),
    }
}

fn manifest(method: &'static str, detail: impl Into<String>) -> V3Failure {
    V3Failure::Manifest {
        method,
        detail: detail.into(),
    }
}

fn bytes(slice: &[u8]) -> ffi::Bytes {
    ffi::Bytes {
        ptr: slice.as_ptr(),
        len: slice.len(),
    }
}

// Read native-owned bytes only while the caller lends them.
unsafe fn borrowed<T>(input: ffi::Bytes, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
    if input.len == 0 {
        Some(read(&[]))
    } else if input.ptr.is_null() || input.len > isize::MAX as usize {
        None
    } else {
        // SAFETY: native callers supply a valid slice for the callback.
        Some(read(unsafe {
            std::slice::from_raw_parts(input.ptr, input.len)
        }))
    }
}

struct Completion {
    header: ffi::CallHeader,
    _request: Vec<u8>,
    method: &'static str,
    bundle_id: String,
    response: Mutex<Option<Result<Vec<u8>, V3Failure>>>,
    ready: Condvar,
}

// SAFETY: the header's borrowed request points into the owned immutable Vec.
// The attachment table is empty. Only the response mutex is mutated.
unsafe impl Send for Completion {}
// SAFETY: the same ownership and immutability rules apply on all threads.
unsafe impl Sync for Completion {}

unsafe extern "C" fn complete(
    user: *mut c_void,
    call_id: u64,
    status: *const ffi::Status,
    response: ffi::Bytes,
    attachments: *const ffi::Attachments,
) {
    // SAFETY: the raw Arc owns the header and request until this callback,
    // including when the host has already timed out.
    let completion = unsafe { Arc::from_raw(user.cast::<Completion>()) };
    let method = completion.method;
    let result = contain(&completion.bundle_id, || {
        if completion.header.call_id != call_id {
            Err(manifest(method, "completion call ID mismatch"))
        } else if let Some(status) = unsafe { status.as_ref() } {
            if status.code != ffi::STATUS_OK {
                let message = unsafe {
                    borrowed(status.message, |s| String::from_utf8_lossy(s).into_owned())
                }
                .unwrap_or_default();
                Err(V3Failure::Status {
                    method,
                    code: status.code,
                    message,
                })
            } else if unsafe { attachments.as_ref() }
                .is_some_and(|attachments| attachments.len != 0)
            {
                Err(manifest(method, "unexpected bootstrap attachments"))
            } else {
                unsafe { borrowed(response, <[u8]>::to_vec) }
                    .ok_or_else(|| manifest(method, "invalid response slice"))
            }
        } else {
            Err(manifest(method, "missing completion status"))
        }
    })
    .unwrap_or_else(|message| {
        Err(V3Failure::Status {
            method,
            code: ffi::STATUS_INTERNAL,
            message,
        })
    });
    let mut slot = completion
        .response
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(result);
    completion.ready.notify_one();
}

#[allow(clippy::too_many_arguments)]
fn exchange<Request, Reply>(
    table: &ffi::BundleTable,
    call: ffi::CallFn,
    encoding: wire::Encoding,
    method_id: u32,
    method: &'static str,
    bundle_id: &str,
    request: &Request,
    timeout: Duration,
) -> Result<Reply, V3Failure>
where
    Request: prost::Message + serde::Serialize,
    Reply: WireMessage,
{
    let request = if encoding == wire::Encoding::Protobuf {
        request.encode_to_vec()
    } else {
        serde_json::to_vec(request).map_err(|error| manifest(method, error.to_string()))?
    };
    let completion = Arc::new(Completion {
        header: ffi::CallHeader {
            struct_size: size_of::<ffi::CallHeader>() as u32,
            call_id: next_call_id().ok_or_else(|| manifest(method, "call IDs exhausted"))?,
            interface_id: dispatch::INTERFACE_HANDSHAKE,
            method_id,
            encoding: encoding as u32,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
            request: bytes(&request),
            attachments: ffi::Attachments {
                ptr: ptr::null(),
                len: 0,
            },
        },
        _request: request,
        method,
        bundle_id: bundle_id.into(),
        response: Mutex::new(None),
        ready: Condvar::new(),
    });
    let mut cancel = 0;
    // The terminal callback owns a reference, even if the waiter times out.
    // If no callback ever arrives, the bundle must still be free to complete
    // later, so the request cannot be reclaimed by the waiter.
    let user = Arc::into_raw(Arc::clone(&completion)).cast_mut().cast();
    // SAFETY: the checked table supplies a v3 call function. The raw Arc
    // keeps the header and its request alive through terminal completion.
    unsafe {
        call(
            table.ctx,
            &completion.header,
            complete,
            user,
            None,
            &mut cancel,
        )
    };
    let slot = completion
        .response
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut slot, _) = completion
        .ready
        .wait_timeout_while(slot, timeout, |slot| slot.is_none())
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let result = slot.take();
    drop(slot);
    let Some(response) = result else {
        if let Some(signal) = table.cancel.filter(|_| cancel != 0) {
            // Advisory only. The terminal callback retains the request.
            unsafe { signal(table.ctx, cancel) };
        }
        return Err(V3Failure::Timeout { method, timeout });
    };
    Packet::<_, ()>::new(response?)
        .decode(encoding as u32)
        .map(|packet| packet.message)
        .map_err(|error| manifest(method, error.to_string()))
}

#[cfg(test)]
#[path = "handshake/tests.rs"]
mod tests;
