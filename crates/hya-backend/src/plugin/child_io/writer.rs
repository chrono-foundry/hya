//! One batched NDJSON writer with a separate lane for reverse-RPC replies.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::plugin::child_io::codec::{FrameError, encode_frame};
use crate::plugin::child_io::rpc::REQUEST_CAPACITY;

const BATCH_BYTES: usize = 8 * 1024;

struct Frame {
    bytes: Vec<u8>,
    queued_at: Instant,
    flushed: Option<oneshot::Sender<()>>,
}

/// Sender for one bounded writer lane.
#[derive(Clone)]
pub struct WriterLane {
    sender: mpsc::Sender<Frame>,
    name: &'static str,
    failure: Arc<OnceLock<String>>,
}

impl WriterLane {
    /// Enqueue an NDJSON frame and wait until its batch is flushed.
    ///
    /// # Errors
    /// Returns serialization or writer I/O errors, or `Closed` after shutdown.
    pub async fn send(&self, frame: &impl Serialize) -> Result<(), FrameError> {
        self.send_bytes(encode_frame(frame)?).await
    }

    async fn send_bytes(&self, bytes: Vec<u8>) -> Result<(), FrameError> {
        let (flushed, receipt) = oneshot::channel();
        self.enqueue(bytes, Some(flushed)).await?;
        receipt.await.map_err(|_| self.stopped())
    }

    /// Send a request and return its response, even if the flush receipt is still pending.
    ///
    /// # Errors
    /// Returns the response error, a writer error, or a closed connection error.
    pub async fn request<T, E>(
        &self,
        frame: &impl Serialize,
        mut response: oneshot::Receiver<Result<T, E>>,
        limit: usize,
        map_error: impl Fn(FrameError) -> E,
    ) -> Result<T, E> {
        let bytes = encode_frame(frame).map_err(&map_error)?;
        if bytes.len() > limit {
            return Err(map_error(FrameError::OversizedLine { limit, id: None }));
        }
        tokio::select! {
            biased;
            result = &mut response => return result.map_err(|_| map_error(FrameError::Closed))?,
            sent = self.send_bytes(bytes) => match sent {
                Ok(()) | Err(FrameError::Closed) => {}
                Err(error) => return Err(map_error(error)),
            }
        }
        response.await.map_err(|_| map_error(FrameError::Closed))?
    }

    /// Enqueue a priority reply without waiting for capacity or a flush.
    ///
    /// # Errors
    /// Returns `ReplyQueueFull` on saturation, a framing error, or a writer failure.
    pub fn try_reply(&self, frame: &impl Serialize) -> Result<(), FrameError> {
        let bytes = encode_frame(frame)?;
        let queued_at = Instant::now();
        let slot = self.sender.try_reserve().map_err(|error| match error {
            mpsc::error::TrySendError::Full(()) => FrameError::ReplyQueueFull,
            mpsc::error::TrySendError::Closed(()) => self.stopped(),
        })?;
        self.queue(
            slot,
            Frame {
                bytes,
                queued_at,
                flushed: None,
            },
        );
        Ok(())
    }

    fn stopped(&self) -> FrameError {
        self.failure
            .get()
            .cloned()
            .map_or(FrameError::Closed, FrameError::Io)
    }

    /// Enqueue a reverse-RPC reply without making the reader wait for its flush.
    ///
    /// # Errors
    /// Returns a serialization error or `Closed` if the writer stops.
    pub async fn reply(&self, frame: &impl Serialize) -> Result<(), FrameError> {
        self.enqueue(encode_frame(frame)?, None).await
    }

    async fn enqueue(
        &self,
        bytes: Vec<u8>,
        flushed: Option<oneshot::Sender<()>>,
    ) -> Result<(), FrameError> {
        let queued_at = Instant::now();
        let slot = self.sender.reserve().await.map_err(|_| self.stopped())?;
        self.queue(
            slot,
            Frame {
                bytes,
                queued_at,
                flushed,
            },
        );
        Ok(())
    }

    fn queue(&self, slot: mpsc::Permit<'_, Frame>, frame: Frame) {
        tracing::trace!(
            lane = self.name,
            queue_depth = REQUEST_CAPACITY - self.sender.capacity(),
            frame_bytes = frame.bytes.len(),
            "stdio frame queued"
        );
        slot.send(frame);
    }
}

/// Start a tracked writer task. Returns the request lane and the priority reply lane.
pub fn spawn<W>(
    writer: W,
    stop: CancellationToken,
    on_error: impl FnOnce(FrameError) + Send + 'static,
) -> (WriterLane, WriterLane, JoinHandle<()>)
where
    W: AsyncWrite + Send + Unpin + 'static,
{
    let (request_tx, mut request_rx) = mpsc::channel(REQUEST_CAPACITY);
    let (priority_tx, mut priority_rx) = mpsc::channel(REQUEST_CAPACITY);
    let failure = Arc::new(OnceLock::new());
    let writer_failure = failure.clone();
    let task = crate::plugin::child_io::io_tasks::spawn(async move {
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            result = write_batches(writer, &mut request_rx, &mut priority_rx, &writer_failure) => result,
        };
        if let Err(error) = result {
            on_error(FrameError::Io(error.to_string()));
        }
    });
    (
        WriterLane {
            sender: request_tx,
            name: "request",
            failure: failure.clone(),
        },
        WriterLane {
            sender: priority_tx,
            name: "reply",
            failure,
        },
        task,
    )
}

async fn write_batches<W: AsyncWrite + Unpin>(
    writer: W,
    request_rx: &mut mpsc::Receiver<Frame>,
    priority_rx: &mut mpsc::Receiver<Frame>,
    failure: &OnceLock<String>,
) -> std::io::Result<()> {
    let mut writer = BufWriter::with_capacity(BATCH_BYTES, writer);
    let mut batch = Vec::with_capacity(REQUEST_CAPACITY);
    let mut deferred_reply = None;
    let mut deferred_request = None;
    let result: std::io::Result<()> = async {
        loop {
            let mut bytes = 0;
            while batch.len() < REQUEST_CAPACITY && bytes < BATCH_BYTES {
                let (frame, deferred) = tokio::select! {
                    biased;
                    Some(frame) = async {
                        match deferred_reply.take() {
                            Some(frame) => Some(frame),
                            None => priority_rx.recv().await,
                        }
                    } => (frame, &mut deferred_reply),
                    Some(frame) = async {
                        match deferred_request.take() {
                            Some(frame) => Some(frame),
                            None => request_rx.recv().await,
                        }
                    } => (frame, &mut deferred_request),
                    () = std::future::ready(()), if !batch.is_empty() => break,
                    else => return Ok(()),
                };
                // Flush explicitly before a frame that would overflow the buffer.
                // A deferred request must yield to replies arriving during that flush.
                if bytes != 0 && frame.bytes.len() > BATCH_BYTES - bytes {
                    *deferred = Some(frame);
                    break;
                }
                // Cancellation can skip a queued frame. Once staged it belongs to the writer.
                if frame
                    .flushed
                    .as_ref()
                    .is_some_and(oneshot::Sender::is_closed)
                {
                    continue;
                }
                bytes += frame.bytes.len();
                batch.push((frame.flushed, frame.queued_at));
                writer.write_all(&frame.bytes).await?;
            }
            writer.flush().await?;
            let flushed_at = Instant::now();
            for (flushed, queued_at) in batch.drain(..) {
                tracing::trace!(
                    writer_wait_ns = (flushed_at - queued_at).as_nanos() as u64,
                    "stdio frame flushed"
                );
                if let Some(flushed) = flushed {
                    let _ = flushed.send(());
                }
            }
        }
    }
    .await;
    if let Err(error) = &result {
        // Publish the cause before dropping any active or deferred receipts.
        let _ = failure.set(error.to_string());
    }
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncBufReadExt, BufReader};

    struct FlushCount(Arc<AtomicUsize>);

    impl AsyncWrite for FlushCount {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn ready_frames_share_one_flush() {
        let flushes = Arc::new(AtomicUsize::new(0));
        let (requests, priority, task) = spawn(
            FlushCount(flushes.clone()),
            CancellationToken::new(),
            |error| panic!("{error}"),
        );
        let (a, b, c) = tokio::join!(requests.send(&1), requests.send(&2), priority.send(&3));
        a.unwrap();
        b.unwrap();
        c.unwrap();
        assert_eq!(flushes.load(Ordering::Relaxed), 1);
        drop((requests, priority));
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn priority_reply_overtakes_request_deferred_during_batch_flush() {
        use tokio::io::AsyncReadExt;

        let (writer, peer) = tokio::io::duplex(256);
        let (requests, priority, task) =
            spawn(writer, CancellationToken::new(), |error| panic!("{error}"));
        let first = "a".repeat(1024);
        let deferred = "b".repeat(BATCH_BYTES - 512);
        let peer = async {
            let mut reader = BufReader::new(peer);
            assert_eq!(reader.read_u8().await.unwrap(), b'"');
            // The first request is flushing because the second did not fit.
            priority.try_reply(&"priority").unwrap();

            let mut tail = String::new();
            reader.read_line(&mut tail).await.unwrap();
            assert_eq!(tail, format!("{first}\"\n"));
            let mut lines = reader.lines();
            for expected in ["priority", deferred.as_str(), "last"] {
                let line = lines.next_line().await.unwrap().unwrap();
                assert_eq!(serde_json::from_str::<String>(&line).unwrap(), expected);
            }
        };
        let (a, b, c, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(
                requests.send(&first),
                requests.send(&deferred),
                requests.send(&"last"),
                peer
            )
        })
        .await
        .unwrap();
        a.unwrap();
        b.unwrap();
        c.unwrap();
        drop((requests, priority));
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "paced writer latency measurement; run separately in release"]
    async fn writer_wait_at_5000_calls_per_second() {
        use std::{process::Stdio, time::Duration};
        use tokio::process::Command;

        const CALLS: usize = 25_000;
        const PERIOD: Duration = Duration::from_micros(200);
        for sample in 1..=3 {
            let mut child = Command::new("python3")
                .args([
                    "-u",
                    "-c",
                    "import sys\nprint('ready')\nprint(sum(1 for _ in sys.stdin.buffer))",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            assert_eq!(output.next_line().await.unwrap().unwrap(), "ready");
            let (requests, priority, writer) = spawn(
                child.stdin.take().unwrap(),
                CancellationToken::new(),
                |error| panic!("{error}"),
            );
            drop(priority);

            let handle = tokio::runtime::Handle::current();
            let (started, last, calls) = tokio::task::spawn_blocking(move || {
                let payload = "x".repeat(1024);
                let started = Instant::now();
                let mut calls = Vec::with_capacity(CALLS);
                for id in 0..CALLS {
                    let target = started + PERIOD * id as u32;
                    std::thread::sleep(target.saturating_duration_since(Instant::now()));
                    let frame = serde_json::json!({
                        "jsonrpc": "2.0", "id": id, "method": "tool/call",
                        "params": {"payload": payload}
                    });
                    let requests = requests.clone();
                    calls.push(handle.spawn(async move {
                        let enqueue = Instant::now();
                        requests.send(&frame).await.unwrap();
                        enqueue.elapsed()
                    }));
                }
                (started, Instant::now(), calls)
            })
            .await
            .unwrap();

            let mut waits = Vec::with_capacity(CALLS);
            for call in calls {
                waits.push(call.await.unwrap());
            }
            writer.await.unwrap();
            assert_eq!(
                output.next_line().await.unwrap().unwrap(),
                CALLS.to_string()
            );
            assert!(child.wait().await.unwrap().success());
            let rate = CALLS as f64 / (last - started).as_secs_f64();
            assert!(
                (4_975.0..5_025.0).contains(&rate),
                "offered rate: {rate:.1}"
            );
            waits.sort_unstable();
            let p99 = waits[(CALLS * 99).div_ceil(100) - 1];
            println!(
                "sample={sample} offered_calls_per_second={rate:.1} flushed={CALLS} p99_us={:.3}",
                p99.as_secs_f64() * 1e6
            );
        }
    }
}
