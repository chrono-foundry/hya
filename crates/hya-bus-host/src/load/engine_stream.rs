//! Host end of a pure decision stream. The caller holds its session work lease
//! while awaiting this exchange. Dropping the exchange closes both directions.
pub mod items;

use super::bus_bridge::Provider;
use super::process_bus::{
    STATUS_INTERNAL, next_stream_id, process_record_bytes, process_stream_limits,
};
use crate::hya_bus::{Error, StreamRequest};
use crate::plugin::{BusStreamEvent, BusStreamFrame, BusStreamReceiver, BusStreamSender};
use crate::runtime_registry::BoundStream;
use hya_domain::domain::SessionId;
use tokio_util::sync::{CancellationToken, DropGuard};

#[cfg(all(unix, feature = "native-v3"))]
use {
    crate::tool_loader::{Conduit, ConduitItem, Slab},
    hya_native_v3_wire::ffi::{
        CONDUIT_RECORD_DATA, ConduitRecordHeader, MEDIA_OPAQUE, STATUS_OK, STATUS_TRY_AGAIN,
    },
};

/// A record target, independent of the negotiated contract and window.
const RECORD_BYTES: usize = 64 * 1024;
pub const BATCH: usize = 8;

#[derive(Clone, Copy)]
struct Lifetime<'a> {
    binding: &'a BoundStream,
    revoked: &'a CancellationToken,
}

impl Lifetime<'_> {
    fn check(&self) -> Result<(), Error> {
        if self.revoked.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.binding.check_live()
    }

    async fn run<T>(&self, io: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        self.check()?;
        let output = tokio::select! {
            biased;
            () = self.revoked.cancelled() => return Err(Error::Cancelled),
            result = io => result,
        };
        self.check()?;
        output
    }
}

/// Both halves borrow the same instance and grant. They may make progress
/// independently, but neither can escape this operation or rebind by name.
pub struct Records<'a> {
    pub writer: Writer<'a>,
    pub reader: Reader<'a>,
    _cancel: DropGuard,
}

pub struct Writer<'a> {
    lifetime: Lifetime<'a>,
    output: Output,
    next: u64,
    limit: usize,
}

pub struct Reader<'a> {
    lifetime: Lifetime<'a>,
    input: Input,
    next: u64,
    remaining: usize,
}

enum Output {
    Process(BusStreamSender),
    #[cfg(all(unix, feature = "native-v3"))]
    Native {
        to: Conduit,
        stream_id: u64,
    },
}

enum Input {
    Process(BusStreamReceiver),
    #[cfg(all(unix, feature = "native-v3"))]
    Native {
        from: Conduit,
        stream_id: u64,
        batch: std::vec::IntoIter<ConduitItem>,
    },
}

impl BoundStream {
    /// Open without a caller capability, session callback or mount cursor.
    pub async fn open<'a>(
        &'a self,
        session: SessionId,
        revoked: &'a CancellationToken,
        max_output_bytes: usize,
    ) -> Result<Records<'a>, Error> {
        let lifetime = Lifetime {
            binding: self,
            revoked,
        };
        let stream_id = next_stream_id();
        let limits = process_stream_limits(None, 0);
        let target = RECORD_BYTES.min(process_record_bytes(&limits));
        let cancel = revoked.child_token();
        let guard = cancel.clone().drop_guard();
        let request = StreamRequest {
            stream_id,
            limits,
            metadata: Vec::new(),
        };
        let peer = lifetime
            .run(self.open_peer(session, cancel, request))
            .await?;
        let (output, input, limit) = match *peer
            .downcast::<Provider>()
            .map_err(|_| Error::Incompatible)?
        {
            Provider::Process(stream) => {
                let limit = stream.send_limit().min(target);
                if limit == 0 {
                    return Err(Error::Limit);
                }
                let (sender, receiver) = stream.split();
                (Output::Process(sender), Input::Process(receiver), limit)
            }
            #[cfg(all(unix, feature = "native-v3"))]
            Provider::Native { side, .. } => (
                Output::Native {
                    to: side.to_bundle,
                    stream_id,
                },
                Input::Native {
                    from: side.from_bundle,
                    stream_id,
                    batch: Default::default(),
                },
                target,
            ),
        };
        Ok(Records {
            writer: Writer {
                lifetime,
                output,
                next: 1,
                limit,
            },
            reader: Reader {
                lifetime,
                input,
                next: 1,
                remaining: max_output_bytes,
            },
            _cancel: guard,
        })
    }
}

impl Writer<'_> {
    pub fn record_bytes(&self) -> usize {
        self.limit
    }

    /// Consume a bounded batch, moving Native allocations straight into slabs.
    /// Callers must discard the stream if a send is interrupted.
    pub async fn send(
        &mut self,
        frames: impl ExactSizeIterator<Item = Vec<u8>> + Send,
    ) -> Result<(), Error> {
        self.send_unless(frames, std::future::pending()).await
    }

    /// Give up if `early` completes while the peer withholds credit. Once a
    /// frame has its credit, the peer may answer before the write is confirmed,
    /// so `early` is not polled then.
    async fn send_unless(
        &mut self,
        frames: impl ExactSizeIterator<Item = Vec<u8>> + Send,
        early: impl Future<Output = Error>,
    ) -> Result<(), Error> {
        if frames.len() > BATCH {
            return Err(Error::Limit);
        }
        let mut seq = self.next;
        let limit = self.limit;
        tokio::pin!(early);
        self.lifetime
            .run(async {
                match &self.output {
                    Output::Process(tx) => {
                        for payload in frames {
                            if payload.len() > limit {
                                return Err(Error::Limit);
                            }
                            let permit = tokio::select! {
                                biased;
                                permit = tx.reserve(payload.len()) => permit,
                                error = &mut early => return Err(error),
                            };
                            permit
                                .map_err(|_| Error::Unavailable)?
                                .send(&BusStreamFrame {
                                    seq,
                                    flags: 0,
                                    payload,
                                })
                                .await
                                .map_err(|_| Error::Unavailable)?;
                            seq += 1;
                        }
                    }
                    #[cfg(all(unix, feature = "native-v3"))]
                    Output::Native { to, stream_id } => {
                        let mut items = std::collections::VecDeque::with_capacity(frames.len());
                        for payload in frames {
                            if payload.len() > limit {
                                return Err(Error::Limit);
                            }
                            items.push_back(ConduitItem {
                                header: ConduitRecordHeader {
                                    kind: CONDUIT_RECORD_DATA,
                                    session_id: 1,
                                    stream_id: *stream_id,
                                    seq,
                                    header_size: size_of::<ConduitRecordHeader>() as u32,
                                    flags: 0,
                                    conflation_key: 0,
                                    slab_id: 0,
                                    slab_offset: 0,
                                    payload_len: 0,
                                },
                                payload: Some(Slab::new(MEDIA_OPAQUE, payload.into_boxed_slice())),
                            });
                            seq += 1;
                        }
                        while !items.is_empty() {
                            match to.push_batch(&mut items).0 {
                                STATUS_OK => break,
                                STATUS_TRY_AGAIN => {
                                    if let Some(next) = items.front() {
                                        tokio::select! {
                                            biased;
                                            ready = to.wait_writable(next) => {
                                                ready.map_err(|_| Error::Unavailable)?;
                                            }
                                            error = &mut early => return Err(error),
                                        }
                                    }
                                }
                                _ => return Err(Error::Unavailable),
                            }
                        }
                    }
                }
                Ok(())
            })
            .await?;
        self.next = seq;
        Ok(())
    }

    pub async fn end(&mut self) -> Result<(), Error> {
        self.lifetime
            .run(async {
                match &self.output {
                    Output::Process(tx) => tx.end(self.next).await.map_err(|_| Error::Unavailable),
                    #[cfg(all(unix, feature = "native-v3"))]
                    Output::Native { to, .. } => {
                        to.wait_drained().await;
                        to.close();
                        Ok(())
                    }
                }
            })
            .await
    }
}

impl Reader<'_> {
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Only a clean half-close is EOF. A transport close never proves that a
    /// provider finished producing a decision.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>, Error> {
        let next = self.next;
        let frame = self
            .lifetime
            .run(async {
                match &mut self.input {
                    Input::Process(rx) => match rx.recv().await {
                        Some(BusStreamEvent::Data(frame))
                            if frame.seq == next && frame.flags == 0 =>
                        {
                            Ok(Some(frame.payload))
                        }
                        Some(BusStreamEvent::End(seq)) if seq == next => Ok(None),
                        Some(BusStreamEvent::Closed(end))
                            if end.from_peer
                                && end.code == crate::plugin::protocol::codes::INTERNAL_ERROR =>
                        {
                            Err(Error::Provider(STATUS_INTERNAL))
                        }
                        Some(BusStreamEvent::Closed(_)) | None => Err(Error::Unavailable),
                        _ => Err(Error::BadReply),
                    },
                    #[cfg(all(unix, feature = "native-v3"))]
                    Input::Native {
                        from,
                        stream_id,
                        batch,
                    } => {
                        if batch.len() == 0 {
                            if from.wait_readable(0).await.is_err() {
                                return if from.is_finished() {
                                    Ok(None)
                                } else {
                                    Err(Error::Unavailable)
                                };
                            }
                            *batch = from
                                .drain_batch(0, BATCH)
                                .map_err(|_| Error::Unavailable)?
                                .into_iter();
                        }
                        let item = batch.next().ok_or(Error::BadReply)?;
                        let h = item.header;
                        if h.kind != CONDUIT_RECORD_DATA
                            || h.stream_id != *stream_id
                            || h.seq != next
                            || h.flags != 0
                            || h.session_id != 1
                        {
                            return Err(Error::BadReply);
                        }
                        Ok(Some(item.payload.map(Slab::into_bytes).unwrap_or_default()))
                    }
                }
            })
            .await?;
        if let Some(bytes) = &frame {
            self.remaining = self
                .remaining
                .checked_sub(bytes.len())
                .ok_or(Error::Limit)?;
            self.next += 1;
        }
        Ok(frame)
    }
}
