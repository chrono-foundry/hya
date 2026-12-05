//! Unwind containment shared by Rust implementations of the C ABI.

use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::task::Poll;

/// Run a boundary operation and reduce an unwind payload to a wire diagnostic.
pub fn contain<T>(bundle_id: &str, f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|panic| {
        let payload = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        let message = format!("panic in bundle {bundle_id}: {payload}");
        if let Err(nested) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
            std::mem::forget(nested);
        }
        message
    })
}

/// Contain unwinds during both polling and destruction of a dispatched future.
pub async fn contain_future<F: Future>(bundle_id: &str, future: F) -> Result<F::Output, String> {
    let mut future = Box::pin(future);
    let result = poll_fn(|cx| match contain(bundle_id, || future.as_mut().poll(cx)) {
        Ok(Poll::Pending) => Poll::Pending,
        Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
        Err(message) => Poll::Ready(Err(message)),
    })
    .await;
    let cleanup = contain(bundle_id, || drop(future));
    result.and_then(|value| cleanup.map(|()| value))
}
