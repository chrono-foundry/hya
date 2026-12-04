//! Reverse RPCs over the host-owned runtime, scoped to one bundle generation.
use std::collections::HashSet;
use std::sync::Arc;

use hya_native_v3_wire::{
    dispatch::host::*,
    ffi::*,
    rpc::{CallError, Encoded, FrameBatch, Packet, WireMessage},
    wire::{self as w, host as h},
};
use hya_tool::host_runtime as abi;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{Attachment, HostRpc, Incoming, Reply, Slab};

mod catalog;
mod codec;
mod events;
pub use codec::{
    decode_event as decode_v3_event, decode_message as decode_v3_message,
    encode_message as encode_v3_message, model as wire_model_ref,
};
mod model;
mod session;
mod storage;
mod tool;
mod turn;

use codec::*;
pub(super) use session::bounded_envelope;

/// Maximum encoded control message or counted frame, excluding attachments.
pub const HOST_MESSAGE_BYTES: usize = 64 * 1024;
const INLINE_TEXT_BYTES: usize = 1024;
const PAGE_ITEMS: usize = 32;

type Request<T> = Packet<T, Attachment>;
type Result<T> = std::result::Result<T, CallError>;
type Response<T> = Result<Request<T>>;

/// A trusted peer reply containing explicit prepared extension events.
pub type PreparedApiReply = (abi::BundleApiResult, Vec<hya_proto::Event>);

/// Host adapter for scope-aware dispatch to a bundle API peer.
#[async_trait::async_trait]
pub trait PreparedApi: Send + Sync {
    /// Invoke the endpoint and return any events explicitly offered by the peer.
    async fn invoke(
        &self,
        call: abi::BundleApiInvocation,
    ) -> std::result::Result<PreparedApiReply, abi::HostError>;
}

/// Receive only live events selected by the subscriber's host-side predicate.
pub type EventSource = dyn Fn(
        Arc<EventInterest>,
    )
        -> std::result::Result<tokio::sync::broadcast::Receiver<hya_proto::Envelope>, abi::HostError>
    + Send
    + Sync;

/// Predicate evaluated before the native subscriber buffers an event.
pub type EventInterest = dyn Fn(&hya_proto::Envelope) -> bool + Send + Sync;

struct Services {
    bundle: String,
    host: Arc<dyn abi::HostRuntime>,
    scoped: abi::ScopedHostRuntime,
    prepared_api: Option<Arc<dyn PreparedApi>>,
    prepared_commit: std::sync::Mutex<()>,
    events: Option<Arc<EventSource>>,
}

macro_rules! runtime_interfaces {
    ($consumer:ident) => {
        $consumer! {
        SessionStore => session_store,
        BundleStorage => bundle_storage,
        TurnRunner => turn_runner,
        ModelCaller => model_caller,
        EventBus => event_bus,
        CatalogReader => catalog_reader,
        ExtensionRegistry => extension_registry,
        ToolHost => tool_host,
        BusyLeases => busy_leases,
        }
    };
}

/// The runtime reverse interfaces offered before a session host is attached.
pub const RUNTIME_HOST_INTERFACES: &[(&str, u32, u32)] = {
    macro_rules! descriptors {
        ($($name:ident => $module:ident),+ $(,)?) => {
            &[$((concat!("hya.native.v3.host.", stringify!($name)), $module::ID, $module::REVISION)),+]
        };
    }
    runtime_interfaces!(descriptors)
};

/// Offer the runtime and tool interfaces to a bundle. Build one dispatcher per
/// generation to bind requests to that generation's authenticated identity.
pub fn runtime_host_rpc(
    bundle: &str,
    host: Arc<dyn abi::HostRuntime>,
    prepared_api: Option<Arc<dyn PreparedApi>>,
) -> HostRpc {
    runtime_host_rpc_with_events(bundle, host, prepared_api, None)
}

/// Build the runtime dispatcher with pre-buffer event selection.
pub fn runtime_host_rpc_with_events(
    bundle: &str,
    host: Arc<dyn abi::HostRuntime>,
    prepared_api: Option<Arc<dyn PreparedApi>>,
    events: Option<Arc<EventSource>>,
) -> HostRpc {
    let services = Arc::new(Services {
        bundle: bundle.to_owned(),
        scoped: abi::ScopedHostRuntime::new(bundle, Arc::clone(&host)),
        host,
        prepared_api,
        prepared_commit: std::sync::Mutex::new(()),
        events,
    });
    macro_rules! route {
        ($($name:ident => $module:ident),+ $(,)?) => {
            HostRpc {
                interfaces: RUNTIME_HOST_INTERFACES.to_vec(),
                dispatch: Some(Arc::new(move |call, packet| {
                    let services = Arc::clone(&services);
                    Box::pin(async move {
                        let options = call.options;
                        let reply = if packet.message.len() > HOST_MESSAGE_BYTES {
                            Err(STATUS_RESOURCE_EXHAUSTED.into())
                        } else {
                            match options.interface_id {
                                $($module::ID => $module::dispatch(
                                    &*services, &call, $module::REVISION, options.method_id,
                                    options.encoding, packet,
                                ).await,)+
                                _ => Err(STATUS_UNIMPLEMENTED.into()),
                            }.and_then(bounded)
                        };
                        Reply::from(reply)
                    })
                })),
            }
        };
    }
    runtime_interfaces!(route)
}

// Inspection can negotiate lease support before a service runtime is attached.
impl busy_leases::Handler<Incoming, Attachment> for Services {}

fn bounded(packet: Encoded<Attachment>) -> Result<Encoded<Attachment>> {
    if packet.message.len() > HOST_MESSAGE_BYTES {
        return Err(STATUS_RESOURCE_EXHAUSTED.into());
    }
    Ok(packet)
}

fn error(code: StatusCode, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
        detail: Vec::new(),
    }
}

fn host_error(err: abi::HostError) -> CallError {
    use abi::HostError::*;
    let code = match err {
        NotFound(_) => STATUS_NOT_FOUND,
        Conflict(_) => STATUS_ABORTED,
        StaleClaim(_) => STATUS_FAILED_PRECONDITION,
        InvalidInput(_) => STATUS_INVALID_ARGUMENT,
        PermissionDenied(_) => STATUS_PERMISSION_DENIED,
        Unavailable(_) => STATUS_UNAVAILABLE,
        Cancelled => STATUS_CANCELLED,
        Storage(_) | Internal(_) => STATUS_INTERNAL,
    };
    error(code, err.to_string())
}

fn invalid(message: impl Into<String>) -> CallError {
    error(STATUS_INVALID_ARGUMENT, message)
}

fn required<T>(value: Option<T>, field: &str) -> Result<T> {
    value.ok_or_else(|| invalid(format!("missing {field}")))
}

fn parse<T: std::str::FromStr>(value: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|err: T::Err| invalid(err.to_string()))
}

pub(super) fn body<M>(packet: &Request<M>, value: &Option<w::AttachmentRef>) -> Result<Value> {
    decode_body(packet, value).map(|body| body.unwrap_or(Value::Null))
}

fn decode_body<M, T: DeserializeOwned>(
    packet: &Request<M>,
    reference: &Option<w::AttachmentRef>,
) -> Result<Option<T>> {
    reference
        .as_ref()
        .map(|reference| {
            let (media, bytes) = attachment(packet, reference)?;
            if media != MEDIA_JSON {
                return Err(invalid("expected a JSON attachment"));
            }
            serde_json::from_slice(bytes).map_err(|err| invalid(err.to_string()))
        })
        .transpose()
}

pub(super) fn attachment<'a, M>(
    packet: &'a Request<M>,
    reference: &w::AttachmentRef,
) -> Result<(u32, &'a [u8])> {
    Ok(match packet.attachment(reference)? {
        Attachment::Bytes { media, data } => (*media, data),
        Attachment::Slab(slab) => (slab.media(), slab.bytes()),
    })
}

pub(super) fn json<M>(packet: &mut Request<M>, value: &impl Serialize) -> Result<w::AttachmentRef> {
    let data = serde_json::to_vec(value).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
    packet.attach(Attachment::Slab(Slab::new(
        MEDIA_JSON,
        data.into_boxed_slice(),
    )))
}

fn text<M>(packet: &mut Request<M>, value: &str) -> Result<(String, Option<w::AttachmentRef>)> {
    if value.len() <= INLINE_TEXT_BYTES {
        return Ok((value.to_owned(), None));
    }
    let reference = packet.attach(Attachment::Slab(Slab::new(
        MEDIA_TEXT,
        value.as_bytes().into(),
    )))?;
    Ok((String::new(), Some(reference)))
}

fn select_json(value: Value, mask: Option<&w::FieldMask>) -> Result<Value> {
    let Some(mask) = mask.filter(|mask| !mask.paths.is_empty()) else {
        return Ok(value);
    };
    let mut selected = Value::Object(Default::default());
    let paths: HashSet<_> = mask.paths.iter().map(String::as_str).collect();
    for path in &paths {
        let keys: Vec<_> = path.split('.').collect();
        if keys.iter().any(|key| key.is_empty()) {
            return Err(invalid("invalid field mask path"));
        }
        if path
            .match_indices('.')
            .any(|(boundary, _)| paths.contains(&path[..boundary]))
        {
            continue;
        }
        if let Some(field) = keys.iter().try_fold(&value, |node, key| node.get(*key)) {
            let mut target = &mut selected;
            for key in keys {
                target = &mut target[key];
            }
            *target = field.clone();
        }
    }
    Ok(selected)
}

fn mask<'a>(
    mask: Option<&'a w::FieldMask>,
    allowed: &[&str],
    defaults: &[&'a str],
) -> Result<HashSet<&'a str>> {
    let Some(mask) = mask.filter(|mask| !mask.paths.is_empty()) else {
        return Ok(defaults.iter().copied().collect());
    };
    if mask
        .paths
        .iter()
        .any(|path| !allowed.contains(&path.as_str()))
    {
        return Err(invalid("unknown field mask path"));
    }
    Ok(mask.paths.iter().map(String::as_str).collect())
}

fn limit(value: u32) -> usize {
    if value == 0 {
        PAGE_ITEMS
    } else {
        (value as usize).min(PAGE_ITEMS)
    }
}

// Query-specific cursors reject accidentally mixing pages from distinct reads.
fn cursor(page: Option<&w::Page>, query: &impl Serialize) -> Result<(usize, usize, [u8; 32])> {
    use sha2::{Digest as _, Sha256};
    let key: [u8; 32] = Sha256::digest(
        serde_json::to_vec(query).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?,
    )
    .into();
    let Some(page) = page else {
        return Ok((0, PAGE_ITEMS, key));
    };
    let offset = match page.cursor.as_slice() {
        [] => 0,
        [tag @ .., a, b, c, d, e, f, g, h] if tag == key => {
            usize::try_from(u64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]))
                .map_err(|_| invalid("invalid page cursor"))?
        }
        _ => {
            return Err(invalid(
                "page cursor belongs to a different query or revision",
            ));
        }
    };
    Ok((offset, limit(page.limit), key))
}

fn next_cursor(key: [u8; 32], next: usize, end: usize) -> Vec<u8> {
    if next >= end {
        return Vec::new();
    }
    [key.as_slice(), &(next as u64).to_be_bytes()].concat()
}

fn fits<M: Serialize>(encoding: u32, message: &M, protobuf_len: usize) -> Result<bool> {
    if encoding == ENCODING_PROTOBUF {
        return Ok(protobuf_len <= HOST_MESSAGE_BYTES);
    }
    Ok(serde_json::to_vec(message)
        .map_err(|e| error(STATUS_INTERNAL, e.to_string()))?
        .len()
        <= HOST_MESSAGE_BYTES)
}

async fn frame<M: WireMessage>(call: &Incoming, packet: Request<M>) -> Result<()> {
    let batch = FrameBatch {
        items: std::num::NonZeroU64::MIN,
        packet,
    }
    .encode(call.options.encoding)?;
    call.send_frame(batch.items.get(), bounded(batch.packet)?)
        .await
        .map_err(Into::into)
}
