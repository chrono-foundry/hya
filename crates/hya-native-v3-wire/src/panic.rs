//! Unwind containment shared by Rust implementations of the C ABI.

use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::task::Poll;

/// Run a boundary operation and reduce an unwind payload to a wire diagnostic.
pub fn contain<T>(bundle_id: &str, f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|p| {
        let s = p
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| p.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        let msg = format!("panic in bundle {bundle_id}: {s}");
        if let Err(n) = catch_unwind(AssertUnwindSafe(|| drop(p))) {
            std::mem::forget(n);
        }
        msg
    })
}

/// Contain unwinds during polling and destruction of a dispatched future.
pub async fn contain_future<F: Future>(bundle_id: &str, future: F) -> Result<F::Output, String> {
    let mut fut = Box::pin(future);
    let res = poll_fn(|cx| match contain(bundle_id, || fut.as_mut().poll(cx)) {
        Ok(Poll::Pending) => Poll::Pending,
        Ok(Poll::Ready(v)) => Poll::Ready(Ok(v)),
        Err(m) => Poll::Ready(Err(m)),
    })
    .await;
    let cleanup = contain(bundle_id, || drop(fut));
    res.and_then(|v| cleanup.map(|()| v))
}
