//! Rust authoring SDK for the native ABI v3 C boundary.
#![deny(missing_docs)]

pub use hya_native_v3_wire::bundle_runtime::AttachmentData;
pub use hya_native_v3_wire::domain::*;
pub use hya_native_v3_wire::rpc::{CallError, FrameBatch, Method, Packet, WireMessage};
pub use hya_native_v3_wire::{conversion, dispatch, wire};
/// JSON values for tool arguments, API bodies, and bundle state.
pub use serde_json;

pub mod conduit;
mod entry;
pub mod reducer;
pub mod test_host;
pub mod tools;

pub use entry::{BundleAuthor, CallContext, HostRuntime, NegotiateContext, Router, ServiceTask};

/// Native terminal status codes.
pub mod status {
    pub use hya_native_v3_wire::ffi::{
        STATUS_ABORTED, STATUS_ALREADY_EXISTS, STATUS_CANCELLED, STATUS_CLOSED, STATUS_DATA_LOSS,
        STATUS_DEADLINE_EXCEEDED, STATUS_FAILED_PRECONDITION, STATUS_INTERNAL,
        STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND, STATUS_OK, STATUS_OUT_OF_RANGE,
        STATUS_PERMISSION_DENIED, STATUS_RESOURCE_EXHAUSTED, STATUS_TRY_AGAIN, STATUS_UNAVAILABLE,
        STATUS_UNIMPLEMENTED,
    };
}

/// This crate's independent SDK version.
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

#[doc(hidden)]
pub mod __private {
    pub use crate::entry::enter;
    pub use hya_native_v3_wire::ffi::{BundleTable, HostTable, StatusCode};
}

pub(crate) type P<M> = Packet<M, AttachmentData>;
pub(crate) type Res<T> = std::result::Result<T, CallError>;
pub(crate) type R<M> = Res<P<M>>;
pub(crate) fn ok(cond: bool, code: u32) -> Res<()> {
    if cond { Ok(()) } else { Err(code.into()) }
}
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
macro_rules! reg_field {
    ($router:expr, $m:path, $f:expr) => {{
        use $m as c;
        $router.register(c::ID, move |b, ctx, q, p| {
            let (m, e) = (q.method, q.context.encoding);
            Box::pin(c::dispatch($f(b), ctx, c::REVISION, m, e, p))
        });
    }};
}
pub(crate) use reg_field;
