use std::io;
use std::sync::Arc;
use std::time::Duration;

use eventsource_stream::{EventStreamError, Eventsource as _};
use futures::StreamExt as _;
use hya_proto::Event;
use serde_json::Value;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::timeout,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::{Decoder, EventStream, ProviderError, stream_error::classify_error_frame};

const MAX_STREAM_BYTES: u32 = 1024 * 1024;

struct Queued {
    item: Result<Event, ProviderError>,
    _bytes: OwnedSemaphorePermit,
}

pub(super) fn start(
    resp: reqwest::Response,
    decoder: Box<dyn Decoder>,
    idle_timeout: Duration,
) -> EventStream {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let budget = Arc::new(Semaphore::new(MAX_STREAM_BYTES as usize));
        tokio::select! {
            // Drop the body even during an idle read or a byte-budget wait.
            biased;
            () = tx.closed() => {}
            () = pump(resp, decoder, &tx, idle_timeout, &budget, MAX_STREAM_BYTES) => {}
        }
    });
    Box::pin(UnboundedReceiverStream::new(rx).map(|queued: Queued| queued.item))
}

#[derive(Default)]
struct ByteCount(usize);

impl io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[allow(
    clippy::expect_used,
    reason = "the stream owns the semaphore and never closes it"
)]
async fn enqueue(
    tx: &mpsc::UnboundedSender<Queued>,
    budget: &Arc<Semaphore>,
    max_stream_bytes: u32,
    item: Result<Event, ProviderError>,
) -> Result<(), ProviderError> {
    let mut payload = ByteCount::default();
    match &item {
        Ok(event) => serde_json::to_writer(&mut payload, event)?,
        Err(error) => payload.0 = error.to_string().len(),
    }
    let bytes = (size_of::<Queued>() + payload.0).min(max_stream_bytes as usize) as u32;
    let permit = Arc::clone(budget)
        .acquire_many_owned(bytes)
        .await
        .expect("stream budget is never closed");
    let _ = tx.send(Queued {
        item,
        _bytes: permit,
    });
    Ok(())
}

/// Drive one established SSE response. Its terminal error is queued once.
#[allow(
    clippy::expect_used,
    reason = "the stream owns the semaphore and never closes it"
)]
async fn pump(
    resp: reqwest::Response,
    mut decoder: Box<dyn Decoder>,
    tx: &mpsc::UnboundedSender<Queued>,
    idle_timeout: Duration,
    budget: &Arc<Semaphore>,
    max_stream_bytes: u32,
) {
    let mut sse = resp.bytes_stream().eventsource();
    let minimum = size_of::<Queued>().min(max_stream_bytes as usize) as u32;
    let result = async {
        loop {
            // Wait for capacity without charging it against provider idle time.
            // There is one producer. The next frame's size is known after
            // decoding, so capacity for that frame is acquired before enqueue.
            drop(
                budget
                    .acquire_many(minimum)
                    .await
                    .expect("stream budget is never closed"),
            );
            let Some(frame) = timeout(idle_timeout, sse.next()).await.map_err(|_| {
                ProviderError::StreamInterrupted(format!(
                    "stalled stream: no SSE frame within {idle_timeout:#?}"
                ))
            })?
            else {
                break;
            };
            let frame = frame.map_err(|error| {
                let message = error.to_string();
                match error {
                    EventStreamError::Transport(_) => ProviderError::StreamInterrupted(message),
                    EventStreamError::Utf8(_) | EventStreamError::Parser(_) => {
                        ProviderError::Http(message)
                    }
                }
            })?;
            if frame.data.contains("\"error\"")
                && let Ok(value) = serde_json::from_str::<Value>(&frame.data)
                && let Some(err) = value
                    .get("error")
                    .filter(|err| err.is_object() || err.is_string())
            {
                return Err(classify_error_frame(
                    err,
                    &value,
                    "provider returned an error",
                ));
            }
            for event in decoder.push(&frame.data)? {
                enqueue(tx, budget, max_stream_bytes, Ok(event)).await?;
            }
        }
        for event in decoder.finish()? {
            enqueue(tx, budget, max_stream_bytes, Ok(event)).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let _ = enqueue(tx, budget, max_stream_bytes, Err(error)).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hya_proto::{MessageId, PartId, SessionId, ToolCallId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::*;

    struct CountedDecoder {
        decoded: Arc<AtomicUsize>,
        session: SessionId,
        message: MessageId,
        part: PartId,
        call: ToolCallId,
    }

    impl Decoder for CountedDecoder {
        fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
            self.decoded.fetch_add(1, Ordering::Relaxed);
            Ok(vec![Event::ToolInputDelta {
                session: self.session,
                message: self.message,
                part: self.part,
                name: "test".into(),
                call: self.call,
                delta: data.into(),
            }])
        }

        fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn stalled_consumer_backpressures_http_without_spending_idle_time() {
        const CAP: u32 = 4096;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let first = "x".repeat(CAP as usize * 2);
        let burst: Vec<_> = (0..16)
            .map(|i| format!("{i:02}{}", "y".repeat(CAP as usize / 2)))
            .collect();
        let first_frame = format!("data: {first}\n\n");
        let burst_frames: String = burst
            .iter()
            .map(|data| format!("data: {data}\n\n"))
            .collect();
        let (resume, paused) = oneshot::channel();
        let upstream = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                first_frame.len() + burst_frames.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(first_frame.as_bytes()).await.unwrap();
            paused.await.unwrap();
            socket.write_all(burst_frames.as_bytes()).await.unwrap();
        });

        let response = reqwest::get(url).await.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let budget = Arc::new(Semaphore::new(CAP as usize));
        let decoded = Arc::new(AtomicUsize::new(0));
        let pumping = tokio::spawn({
            let budget = budget.clone();
            let decoder = CountedDecoder {
                decoded: decoded.clone(),
                session: SessionId::new(),
                message: MessageId::new(),
                part: PartId::new(),
                call: ToolCallId::new(),
            };
            async move {
                pump(
                    response,
                    Box::new(decoder),
                    &tx,
                    Duration::from_secs(1),
                    &budget,
                    CAP,
                )
                .await;
            }
        });

        timeout(Duration::from_secs(5), async {
            while rx.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            budget.available_permits(),
            0,
            "oversized item charges the whole budget"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        resume.send(()).unwrap();
        let oversized = rx.recv().await.unwrap();
        assert_eq!(oversized._bytes.num_permits(), CAP as usize);
        assert!(
            matches!(oversized.item, Ok(Event::ToolInputDelta { delta, .. }) if delta == first)
        );
        drop(oversized._bytes);

        // Only one of these frames fits at a time. Intake can decode one
        // more frame before it has to wait for capacity again.
        timeout(Duration::from_secs(5), async {
            while decoded.load(Ordering::Relaxed) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            rx.len(),
            1,
            "each normal event costs more than half the budget"
        );
        assert_eq!(
            decoded.load(Ordering::Relaxed),
            3,
            "intake stopped after one frame of lookahead"
        );

        timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            while let Some(queued) = rx.recv().await {
                let Event::ToolInputDelta { delta, .. } = queued.item.unwrap() else {
                    panic!("expected tool input");
                };
                received.push(delta);
            }
            assert_eq!(received, burst);
        })
        .await
        .unwrap();
        assert_eq!(budget.available_permits(), CAP as usize);
        upstream.await.unwrap();
        pumping.await.unwrap();
    }
}
