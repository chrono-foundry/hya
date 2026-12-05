use std::future::{Future as _, poll_fn};
use std::io;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::{Stream, StreamExt as _};
use hya_native_v3_wire::domain::Event;
use serde_json::Value;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::{Instant, sleep},
};
use tokio_stream::wrappers::UnboundedReceiverStream;

use super::RequestSlot;
use super::host_codec::{HostDecoder, SseRead};
use crate::provider::{
    ProviderError,
    router::BatchEventStream,
    stream_error::classify_error_frame,
    wire::{BatchCoalescer, ChunkDecoder},
};

const MAX_STREAM_BYTES: u32 = 1024 * 1024;

struct Queued {
    item: Result<Vec<Event>, ProviderError>,
    _bytes: OwnedSemaphorePermit,
}

pub(super) fn start(
    resp: reqwest::Response,
    slot: RequestSlot,
    decoder: Box<dyn ChunkDecoder>,
    idle_timeout: Duration,
) -> BatchEventStream {
    start_decoder(resp, slot, ReadDecoder::Legacy(decoder), idle_timeout)
}

pub(super) fn start_host(
    resp: reqwest::Response,
    slot: RequestSlot,
    decoder: Box<dyn HostDecoder>,
    idle_timeout: Duration,
) -> BatchEventStream {
    start_decoder(resp, slot, ReadDecoder::Host(decoder), idle_timeout)
}

enum ReadDecoder {
    Legacy(Box<dyn ChunkDecoder>),
    Host(Box<dyn HostDecoder>),
}

fn start_decoder(
    resp: reqwest::Response,
    slot: RequestSlot,
    decoder: ReadDecoder,
    idle_timeout: Duration,
) -> BatchEventStream {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let budget = Arc::new(Semaphore::new(MAX_STREAM_BYTES as usize));
        tokio::select! {
            // Drop the body even during an idle read or a byte-budget wait.
            biased;
            () = tx.closed() => {}
            () = pump_decoder(resp.bytes_stream(), decoder, &tx, idle_timeout, &budget, MAX_STREAM_BYTES) => {}
        }
        drop(slot);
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
    item: Result<Vec<Event>, ProviderError>,
) -> Result<(), ProviderError> {
    let mut bytes = ByteCount(size_of::<Queued>());
    match &item {
        Ok(events) => {
            bytes.0 += events.capacity() * size_of::<Event>();
            for event in events {
                serde_json::to_writer(&mut bytes, event)?;
            }
        }
        Err(error) => bytes.0 += error.to_string().len(),
    }
    let permit = Arc::clone(budget)
        .acquire_many_owned(bytes.0.min(max_stream_bytes as usize) as u32)
        .await
        .expect("stream budget is never closed");
    let _ = tx.send(Queued {
        item,
        _bytes: permit,
    });
    Ok(())
}

/// The incomplete frame and line-ending state that can cross read boundaries.
#[derive(Default)]
struct Framing {
    pending: Vec<u8>,
    in_line: bool,
    skip_lf: bool,
    skip_lf_count: bool,
    comment: bool,
    bom: usize,
}

impl Framing {
    fn decode_read(
        &mut self,
        read: &[u8],
        decoder: &mut dyn ChunkDecoder,
        batch: &mut Vec<Event>,
    ) -> Result<(), ProviderError> {
        self.frames(read, |data| {
            decoder.push_chunk(
                data,
                &mut BatchCoalescer {
                    events: batch,
                    merge: true,
                },
            )
        })
    }

    fn frames(
        &mut self,
        read: &[u8],
        mut accept: impl FnMut(&str) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        const BOM: &[u8] = b"\xef\xbb\xbf";
        let mut read = read;
        while self.bom < BOM.len() {
            let Some((&byte, rest)) = read.split_first() else {
                return Ok(());
            };
            if byte != BOM[self.bom] {
                self.pending.extend_from_slice(&BOM[..self.bom]);
                self.in_line = self.bom != 0;
                self.bom = BOM.len();
                break;
            }
            self.bom += 1;
            read = rest;
        }

        let mut start = 0;
        let mut tail = read;
        while let Some(&first) = tail.first() {
            let offset = read.len() - tail.len();
            let skip_lf_count = std::mem::take(&mut self.skip_lf_count);
            if std::mem::take(&mut self.skip_lf) && first == b'\n' {
                tail = &tail[1..];
                if start == offset {
                    if skip_lf_count {
                        self.retain(b"\n")?;
                    }
                    start += 1;
                }
                continue;
            }
            if !self.in_line && first == b':' {
                self.retain(&read[start..offset])?;
                self.comment = true;
            }
            let Some(end) = tail.iter().position(|&byte| matches!(byte, b'\r' | b'\n')) else {
                self.in_line = true;
                break;
            };
            let is_cr = tail[end] == b'\r';
            let index = offset + end;
            tail = &tail[end + 1..];
            let was_comment = std::mem::take(&mut self.comment);
            if was_comment {
                start = index + 1;
            }
            if std::mem::take(&mut self.in_line) || end != 0 {
                self.skip_lf = is_cr;
                self.skip_lf_count = is_cr && !was_comment;
                continue;
            }
            self.skip_lf = is_cr;
            self.skip_lf_count = false;

            let piece = &read[start..index];
            if self.pending.is_empty() {
                Self::check_frame_len(piece.len())?;
                decode_frame(piece, &mut accept)?;
            } else {
                self.retain(piece)?;
                decode_frame(&self.pending, &mut accept)?;
                self.pending.clear();
            }
            start = index + 1;
        }
        if !self.comment {
            self.retain(&read[start..])?;
        }
        Ok(())
    }

    fn retain(&mut self, bytes: &[u8]) -> Result<(), ProviderError> {
        let max = MAX_STREAM_BYTES as usize;
        let len = self.pending.len() + bytes.len();
        Self::check_frame_len(len)?;
        if len > self.pending.capacity() {
            let capacity = len.max(self.pending.capacity().saturating_mul(2)).min(max);
            self.pending.reserve_exact(capacity - self.pending.len());
        }
        self.pending.extend_from_slice(bytes);
        Ok(())
    }

    fn check_frame_len(len: usize) -> Result<(), ProviderError> {
        if len > MAX_STREAM_BYTES as usize {
            return Err(ProviderError::Http(format!(
                "SSE frame exceeds {MAX_STREAM_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

fn decode_frame(
    frame: &[u8],
    accept: &mut impl FnMut(&str) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let frame = std::str::from_utf8(frame)
        .map_err(|error| ProviderError::Http(format!("UTF8 error: {error}")))?;
    let mut data = frame.split(['\r', '\n']).filter_map(|line| {
        line.strip_prefix("data:")
            .map(|value| value.strip_prefix(' ').unwrap_or(value))
            .or_else(|| (line == "data").then_some(""))
    });
    let Some(first) = data.next() else {
        return Ok(());
    };
    let joined;
    let data = if let Some(second) = data.next() {
        joined = [first, second]
            .into_iter()
            .chain(data)
            .collect::<Vec<_>>()
            .join("\n");
        &joined
    } else {
        first
    };
    if crate::provider::openai::may_have_error_field(data)
        && let Ok(value) = serde_json::from_str::<Value>(data)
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
    accept(data)
}

/// Drive one established SSE response. Its terminal error is queued once.
#[allow(
    clippy::expect_used,
    reason = "the stream owns the semaphore and never closes it"
)]
async fn pump_decoder(
    reads: impl Stream<Item = reqwest::Result<impl AsRef<[u8]> + Send>> + Unpin,
    mut decoder: ReadDecoder,
    tx: &mpsc::UnboundedSender<Queued>,
    idle_timeout: Duration,
    budget: &Arc<Semaphore>,
    max_stream_bytes: u32,
) {
    let mut reads = reads;
    let mut framing = Framing::default();
    let mut idle = pin!(sleep(Duration::ZERO));
    let minimum = size_of::<Queued>().min(max_stream_bytes as usize) as u32;
    let result = async {
        loop {
            // There is one producer. Wait for capacity before polling the body,
            // then charge the actual batch size before enqueue.
            if budget.available_permits() < minimum as usize {
                drop(
                    budget
                        .acquire_many(minimum)
                        .await
                        .expect("stream budget is never closed"),
                );
            }
            let mut armed = false;
            let Some(read) = poll_fn(|cx| {
                if let Poll::Ready(read) = Pin::new(&mut reads).poll_next(cx) {
                    return Poll::Ready(Ok(read));
                }
                if !armed {
                    let Some(deadline) = Instant::now().checked_add(idle_timeout) else {
                        return Poll::Pending;
                    };
                    idle.as_mut().reset(deadline);
                    armed = true;
                }
                idle.as_mut().poll(cx).map(|()| {
                    Err(ProviderError::StreamInterrupted(format!(
                        "stalled stream: no network read within {idle_timeout:#?}"
                    )))
                })
            })
            .await?
            else {
                break;
            };
            let read = read.map_err(|error| {
                ProviderError::StreamInterrupted(format!("Transport error: {error}"))
            })?;
            let mut batch = Vec::new();
            let decoded = match &mut decoder {
                ReadDecoder::Legacy(decoder) => {
                    framing.decode_read(read.as_ref(), decoder.as_mut(), &mut batch)
                }
                ReadDecoder::Host(decoder) => {
                    let mut input = SseRead::default();
                    let parsed = framing.frames(read.as_ref(), |data| {
                        let start = input.data.len();
                        input.data.extend_from_slice(data.as_bytes());
                        input.frames.push(start..input.data.len());
                        Ok(())
                    });
                    let mut events = Vec::new();
                    let decoded = decoder.read(input, false, &mut events).await;
                    BatchCoalescer {
                        events: &mut batch,
                        merge: true,
                    }
                    .extend(events);
                    decoded.and(parsed)
                }
            };
            if !batch.is_empty() {
                enqueue(tx, budget, max_stream_bytes, Ok(batch)).await?;
            }
            decoded?;
        }
        // SSE dispatch requires a blank line. At EOF only the decoder's
        // final events remain to be delivered.
        let mut events = Vec::new();
        match &mut decoder {
            ReadDecoder::Legacy(decoder) => decoder.finish_chunk(&mut BatchCoalescer {
                events: &mut events,
                merge: true,
            })?,
            ReadDecoder::Host(decoder) => {
                decoder.read(SseRead::default(), true, &mut events).await?
            }
        }
        if !events.is_empty() {
            enqueue(tx, budget, max_stream_bytes, Ok(events)).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let _ = enqueue(tx, budget, max_stream_bytes, Err(error)).await;
    }
}

#[cfg(test)]
async fn pump(
    reads: impl Stream<Item = reqwest::Result<impl AsRef<[u8]> + Send>> + Unpin,
    decoder: Box<dyn ChunkDecoder>,
    tx: &mpsc::UnboundedSender<Queued>,
    idle_timeout: Duration,
    budget: &Arc<Semaphore>,
    max_stream_bytes: u32,
) {
    pump_decoder(
        reads,
        ReadDecoder::Legacy(decoder),
        tx,
        idle_timeout,
        budget,
        max_stream_bytes,
    )
    .await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::{poll, stream};
    use hya_native_v3_wire::domain::{MessageId, PartId, SessionId, ToolCallId};

    use super::*;
    use crate::provider::{Decoder, OpenAiChatDecoder};

    #[tokio::test(start_paused = true)]
    async fn batch_counts_and_receiver_wakes_follow_reads() {
        use std::cell::Cell;
        use std::task::{Context, Wake, Waker};

        #[derive(Default)]
        struct ReceiverWakes(AtomicUsize);

        impl Wake for ReceiverWakes {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        const FRAMES: usize = 100;
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
        for frames_per_read in [1, 50] {
            let read = frame.repeat(frames_per_read);
            let ready = Cell::new(false);
            let eof = Cell::new(false);
            let reads = stream::poll_fn(|_| {
                if ready.replace(false) {
                    Poll::Ready(Some(Ok(read.as_bytes())))
                } else if eof.get() {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            });
            let (tx, mut rx) = mpsc::unbounded_channel();
            let wakes = Arc::new(ReceiverWakes::default());
            let waker = Waker::from(wakes.clone());
            let mut cx = Context::from_waker(&waker);
            let budget = Arc::new(Semaphore::new(MAX_STREAM_BYTES as usize));
            let mut pumping = pin!(pump(
                reads,
                Box::new(OpenAiChatDecoder::new(SessionId::new(), MessageId::new())),
                &tx,
                Duration::from_secs(1),
                &budget,
                MAX_STREAM_BYTES,
            ));
            let mut batch_count = 0;
            let mut event_count = 0;
            let mut text_bytes = 0;
            for _ in 0..(FRAMES / frames_per_read) {
                assert!(rx.poll_recv(&mut cx).is_pending());
                ready.set(true);
                assert!(poll!(&mut pumping).is_pending());
                let events = rx.try_recv().unwrap().item.unwrap();
                batch_count += 1;
                event_count += events.len();
                for event in events {
                    if let Event::TextDelta { delta, .. } = event {
                        text_bytes += delta.len();
                    }
                }
                assert!(rx.is_empty());
            }
            let receiver_wakes = wakes.0.load(Ordering::Relaxed);
            assert_eq!(text_bytes, FRAMES);
            assert_eq!(batch_count, FRAMES / frames_per_read);
            assert_eq!(event_count, batch_count + 1);
            assert_eq!(receiver_wakes, batch_count);
            eof.set(true);
            assert!(poll!(&mut pumping).is_ready());
            assert_eq!(rx.try_recv().unwrap().item.unwrap().len(), 2);
            println!(
                "frames_per_read={frames_per_read} batch_count={batch_count} event_count={event_count} receiver_wakes={receiver_wakes}"
            );
        }
    }

    #[test]
    fn heartbeats_never_accumulate_pending_bytes() {
        let mut framing = Framing::default();
        let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
        let mut batch = Vec::new();
        // Test a split BOM, comments split across reads, and CRLF split across reads.
        for read in [b"\xef".as_slice(), b"\xbb", b"\xbf"] {
            framing.decode_read(read, &mut decoder, &mut batch).unwrap();
        }
        for _ in 0..100_000 {
            for read in [b": heart".as_slice(), b"beat\r", b"\n"] {
                framing.decode_read(read, &mut decoder, &mut batch).unwrap();
                assert_eq!(framing.pending.capacity(), 0);
                assert!(batch.is_empty());
            }
        }
        println!("heartbeats=100000 pending_bytes=0 pending_capacity=0");
    }

    #[test]
    fn frame_limit_flushes_earlier_events_and_bounds_retained_capacity() {
        let mut framing = Framing::default();
        let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
        let mut batch = Vec::new();
        let read = [
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n".as_slice(),
            &vec![b'x'; MAX_STREAM_BYTES as usize],
        ]
        .concat();
        framing
            .decode_read(&read, &mut decoder, &mut batch)
            .unwrap();
        assert_eq!(framing.pending.len(), MAX_STREAM_BYTES as usize);
        assert_eq!(framing.pending.capacity(), MAX_STREAM_BYTES as usize);
        let error = framing
            .decode_read(b"x", &mut decoder, &mut batch)
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::Http(message) if message == "SSE frame exceeds 1048576 bytes")
        );
        assert!(
            matches!(batch.as_slice(), [Event::TextStart { .. }, Event::TextDelta { delta, .. }] if delta == "ok")
        );
        assert_eq!(framing.pending.len(), MAX_STREAM_BYTES as usize);
    }

    #[tokio::test]
    async fn batches_per_read_and_flushes_before_error() {
        for failure in [
            r#"{"error":{"type":"server_error","message":"failed"}}"#,
            "{",
            r#"{"choices":[{"delta":{"content":"text"}}],"ignored":1e999}"#,
        ] {
            let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"é\"}}]}\r\n\r\n";
            let split = frame.find('é').unwrap() + 1;
            let read1 = [
                b"\xef\xbb\xbfevent: message\r\n: keepalive\r\n".as_slice(),
                &frame.as_bytes()[..split],
            ]
            .concat();
            let read2 = frame.as_bytes()[split..frame.len() - 1].to_vec();
            let read3 = format!("\n{}", frame.repeat(50));
            let read4 = format!("{frame}data: {failure}\n\n{frame}");
            let reads = [read1, read2, read3.into_bytes(), read4.into_bytes()];
            let read_count = AtomicUsize::new(0);
            let (tx, mut rx) = mpsc::unbounded_channel();
            pump(
                stream::iter(reads)
                    .inspect(|_| {
                        read_count.fetch_add(1, Ordering::Relaxed);
                    })
                    .map(Ok),
                Box::new(OpenAiChatDecoder::new(SessionId::new(), MessageId::new())),
                &tx,
                Duration::from_secs(1),
                &Arc::new(Semaphore::new(MAX_STREAM_BYTES as usize)),
                MAX_STREAM_BYTES,
            )
            .await;
            assert_eq!(read_count.load(Ordering::Relaxed), 4);
            assert_eq!(rx.len(), 4); // Three data batches and one terminal error.
            let mut part = None;
            for (i, expected) in ["é".into(), "é".repeat(50), "é".into()]
                .into_iter()
                .enumerate()
            {
                let batch = rx.try_recv().unwrap().item.unwrap();
                let delta = if i == 0 {
                    let [Event::TextStart { part: started, .. }, delta] = batch.as_slice() else {
                        panic!("expected one open text part and its delta");
                    };
                    part = Some(*started);
                    delta
                } else {
                    let [delta] = batch.as_slice() else {
                        panic!("expected one coalesced delta");
                    };
                    delta
                };
                assert!(matches!(delta, Event::TextDelta { part: id, delta, .. }
                    if Some(*id) == part && delta == &expected));
            }
            let error = rx.try_recv().unwrap().item.unwrap_err();
            if failure.contains("server_error") {
                assert!(error.to_string().contains("server_error"));
            } else {
                assert!(matches!(error, ProviderError::Json(_)));
            }
            println!(
                "SSE counts: reads=4 decoded_content_frames=52 data_batches=3 text_deltas=3 errors=1"
            );
        }
    }

    #[test]
    fn coalescing_preserves_variant_and_part_boundaries() {
        let session = SessionId::new();
        let message = MessageId::new();
        let part = PartId::new();
        let other = PartId::new();
        let call = ToolCallId::new();
        let text = |part| Event::TextDelta {
            session,
            message,
            part,
            delta: "t".into(),
        };
        let reasoning = || Event::ReasoningDelta {
            session,
            message,
            part,
            delta: "r".into(),
        };
        let tool = |part| Event::ToolInputDelta {
            session,
            message,
            part,
            call,
            name: "test".into(),
            delta: "u".into(),
        };
        let mut batch = Vec::new();
        BatchCoalescer {
            events: &mut batch,
            merge: true,
        }
        .extend(vec![
            text(part),
            text(part),
            reasoning(),
            reasoning(),
            text(part),
            text(other),
            tool(part),
            tool(other),
            tool(other),
            Event::TextEnd {
                session,
                message,
                part,
            },
            tool(other),
        ]);
        let [
            Event::TextDelta { delta: t, .. },
            Event::ReasoningDelta { delta: r, .. },
            Event::TextDelta { part: a, .. },
            Event::TextDelta { part: b, .. },
            Event::ToolInputDelta { part: c, .. },
            Event::ToolInputDelta {
                part: d, delta: u, ..
            },
            Event::TextEnd { .. },
            Event::ToolInputDelta { delta: last, .. },
        ] = batch.as_slice()
        else {
            panic!("unexpected coalescing: {batch:?}");
        };
        assert_eq!(
            (t.as_str(), r.as_str(), u.as_str(), last.as_str()),
            ("tt", "rr", "uu", "u")
        );
        assert_eq!((*a, *b, *c, *d), (part, other, part, other));
    }

    #[tokio::test]
    async fn multiline_and_cr_only_dispatch_and_eof_finishes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        pump(
            stream::iter([Ok(b"event: message\rdata: {\"choices\": [\rdata: {\"delta\":{\"content\":\"hi\"}}]}\r\rdata: discarded")]),
            Box::new(OpenAiChatDecoder::new(SessionId::new(), MessageId::new())),
            &tx,
            Duration::from_secs(1),
            &Arc::new(Semaphore::new(MAX_STREAM_BYTES as usize)),
            MAX_STREAM_BYTES,
        ).await;
        assert!(matches!(rx.try_recv().unwrap().item.unwrap().as_slice(),
            [Event::TextStart { .. }, Event::TextDelta { delta, .. }] if delta == "hi"));
        assert!(matches!(
            rx.try_recv().unwrap().item.unwrap().as_slice(),
            [Event::TextEnd { .. }, Event::MessageFinished { .. }]
        ));
        assert!(rx.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn byte_budget_stops_reads_without_spending_idle_time() {
        const CAP: u32 = 8192;
        let frame = |size| {
            format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                "x".repeat(size)
            )
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let budget = Arc::new(Semaphore::new(CAP as usize));
        let read_count = AtomicUsize::new(0);
        let idle = Duration::from_secs(1);
        let mut pumping = Box::pin(pump(
            stream::iter([
                frame(CAP as usize * 2),
                frame(CAP as usize / 2),
                frame(CAP as usize / 2),
            ])
            .inspect(|_| {
                read_count.fetch_add(1, Ordering::Relaxed);
            })
            .map(Ok),
            Box::new(OpenAiChatDecoder::new(SessionId::new(), MessageId::new())),
            &tx,
            idle,
            &budget,
            CAP,
        ));
        assert!(poll!(&mut pumping).is_pending());
        assert_eq!(read_count.load(Ordering::Relaxed), 1);
        assert_eq!(budget.available_permits(), 0);
        tokio::time::advance(idle * 2).await;
        assert!(poll!(&mut pumping).is_pending());
        assert_eq!(read_count.load(Ordering::Relaxed), 1);

        let oversized = rx.try_recv().unwrap();
        assert_eq!(oversized._bytes.num_permits(), CAP as usize);
        drop(oversized);
        assert!(poll!(&mut pumping).is_pending());
        assert_eq!(read_count.load(Ordering::Relaxed), 3);
        assert_eq!(rx.len(), 1);
        tokio::time::advance(idle * 2).await;
        assert!(poll!(&mut pumping).is_pending());
        assert_eq!(rx.len(), 1);

        let first = rx.try_recv().unwrap();
        let normal = first._bytes.num_permits();
        assert!(normal > CAP as usize / 2 && normal < CAP as usize);
        // The pending batch has reserved the remaining permits.
        assert_eq!(budget.available_permits(), 0);
        drop(first);
        assert!(poll!(&mut pumping).is_ready());
        assert_eq!(rx.len(), 2); // Second normal batch and EOF batch.
        assert_eq!(rx.try_recv().unwrap()._bytes.num_permits(), normal);
        assert!(rx.try_recv().unwrap().item.is_ok());
        assert_eq!(budget.available_permits(), CAP as usize);
        println!(
            "Budget counts: capacity={CAP} oversized_charge={CAP} normal_charge={normal} reads_at_full=1 reads_with_lookahead=3 idle_errors=0 released={CAP}"
        );
    }

    #[test]
    fn frame_size_limit_is_consistent_across_crlf_read_splits() {
        struct NoopDecoder;
        impl Decoder for NoopDecoder {
            fn push(&mut self, _data: &str) -> Result<Vec<Event>, ProviderError> {
                Ok(Vec::new())
            }

            fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
                Ok(Vec::new())
            }
        }

        let max = MAX_STREAM_BYTES as usize;
        let mut raw = Vec::with_capacity(max + 3);
        raw.extend_from_slice(b"data:");
        raw.resize(max - 1, b'a');
        raw.extend_from_slice(b"\r\n\r\n");

        // Unsplit: frame bytes before blank line are (max - 1) + 2 = max + 1 -> rejected.
        let mut unsplit = Framing::default();
        let mut dec: Box<dyn Decoder> = Box::new(NoopDecoder);
        let mut batch = Vec::new();
        assert!(unsplit.decode_read(&raw, &mut dec, &mut batch).is_err());

        // Split immediately after the first '\r': must also reject identically.
        let split_at = max; // right after first '\r'
        let mut split = Framing::default();
        let mut dec: Box<dyn Decoder> = Box::new(NoopDecoder);
        let mut batch = Vec::new();
        assert!(
            split
                .decode_read(&raw[..split_at], &mut dec, &mut batch)
                .is_ok()
        );
        assert!(
            split
                .decode_read(&raw[split_at..], &mut dec, &mut batch)
                .is_err()
        );

        // Exact limit (max - 2 data bytes + "\r\n" = max bytes): accepted both unsplit and split.
        let mut exact = Vec::with_capacity(max + 2);
        exact.extend_from_slice(b"data:");
        exact.resize(max - 2, b'a');
        exact.extend_from_slice(b"\r\n\r\n");

        let mut unsplit_ok = Framing::default();
        let mut dec: Box<dyn Decoder> = Box::new(NoopDecoder);
        let mut batch = Vec::new();
        assert!(unsplit_ok.decode_read(&exact, &mut dec, &mut batch).is_ok());

        let mut split_ok = Framing::default();
        let mut dec: Box<dyn Decoder> = Box::new(NoopDecoder);
        let mut batch = Vec::new();
        assert!(
            split_ok
                .decode_read(&exact[..max - 1], &mut dec, &mut batch)
                .is_ok()
        );
        assert!(
            split_ok
                .decode_read(&exact[max - 1..], &mut dec, &mut batch)
                .is_ok()
        );
    }
}
