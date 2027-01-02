//! Batched, lossless item framing for pure Engine Bus streams.
use crate::{
    CallContext, CallError, EXHAUSTED, INVALID,
    bus::AcceptBusStreamRequest,
    conduit::{CONDUIT_RECORD_DATA, Conduit, ConduitBatch, ConduitRecord},
};
use prost::Message;
use std::borrow::Cow;

pub mod compaction;
pub mod context;

async fn expect(io: &mut DecisionStream<'_>, expected: u8) -> Result<Vec<u8>, CallError> {
    let (tag, data) = io.read().await?;
    if tag != expected {
        return Err(INVALID.into());
    }
    Ok(data.into_owned())
}

async fn read<T: Message + Default>(io: &mut DecisionStream<'_>, tag: u8) -> Result<T, CallError> {
    let (found, data) = io.read().await?;
    if found != tag {
        return Err(INVALID.into());
    }
    T::decode(data.as_ref()).map_err(|_| INVALID.into())
}

/// Answer one tools/select stream with the same decision as unary Execute.
pub async fn serve_tools(
    mut io: DecisionStream<'_>,
    select: impl FnOnce(
        crate::engine::tools::ToolSelectionInput,
    ) -> Result<crate::engine::tools::ToolSelection, CallError>,
) -> Result<(), CallError> {
    use crate::engine::tools::{select_request_tag, select_response_tag};
    let input = read(&mut io, select_request_tag::INPUT).await?;
    io.message(select_response_tag::DECISION, &select(input)?)
        .await?;
    io.finish().await
}

fn text(data: Vec<u8>) -> Result<String, CallError> {
    String::from_utf8(data).map_err(|_| INVALID.into())
}

const BATCH: usize = 8;
const HEADER: usize = 5;

/// Both directions of one accepted decision. Owned by the service worker.
pub struct DecisionStream<'a> {
    id: u64,
    recv: Conduit<'a>,
    send: Conduit<'a>,
    incoming: ConduitBatch,
    record: Vec<u8>,
    offset: usize,
    next: u64,
    limit: usize,
    outgoing: ConduitBatch,
    pending: Vec<u8>,
    sent: u64,
}

impl<'a> DecisionStream<'a> {
    /// Bind both conduits after matching the exact spec and mount handle.
    pub fn new(ctx: &'a CallContext<'_>, req: &AcceptBusStreamRequest) -> Result<Self, CallError> {
        let recv = req.recv_conduit.as_ref().ok_or(INVALID)?;
        let send = req.send_conduit.as_ref().ok_or(INVALID)?;
        let limit = send.max_record_bytes.min(64 << 10) as usize;
        if limit < HEADER || req.stream_id == 0 {
            return Err(INVALID.into());
        }
        Ok(Self {
            id: req.stream_id,
            recv: ctx.conduit(recv.id)?,
            send: ctx.conduit(send.id)?,
            incoming: ConduitBatch::new(),
            record: Vec::new(),
            offset: 0,
            next: 1,
            limit,
            outgoing: ConduitBatch::new(),
            pending: Vec::new(),
            sent: 0,
        })
    }

    async fn refill(&mut self) -> Result<(), CallError> {
        if self.offset < self.record.len() {
            return Ok(());
        }
        if self.incoming.is_empty() {
            self.incoming = self.recv.read(0, BATCH).await?;
        }
        let frame = self.incoming.pop_front().ok_or(INVALID)?;
        if frame.kind != CONDUIT_RECORD_DATA
            || frame.flags != 0
            || frame.stream_id != self.id
            || frame.session_id != 1
            || frame.seq != self.next
            || frame.payload.is_empty()
        {
            return Err(INVALID.into());
        }
        self.next += 1;
        self.record = frame.payload;
        self.offset = 0;
        Ok(())
    }

    /// Read a complete logical item. Contiguous bodies borrow the drained record.
    pub async fn read(&mut self) -> Result<(u8, Cow<'_, [u8]>), CallError> {
        let mut header = [0; HEADER];
        let mut filled = 0;
        while filled < HEADER {
            self.refill().await?;
            let n = (self.record.len() - self.offset).min(HEADER - filled);
            header[filled..filled + n].copy_from_slice(&self.record[self.offset..self.offset + n]);
            filled += n;
            self.offset += n;
        }
        let [tag, a, b, c, d] = header;
        if tag == 0 {
            return Err(INVALID.into());
        }
        let size = u32::from_le_bytes([a, b, c, d]) as usize;
        if size <= self.record.len() - self.offset {
            let start = self.offset;
            self.offset += size;
            return Ok((tag, Cow::Borrowed(&self.record[start..self.offset])));
        }
        let mut body = Vec::new();
        while body.len() < size {
            self.refill().await?;
            let n = (self.record.len() - self.offset).min(size - body.len());
            body.extend_from_slice(&self.record[self.offset..self.offset + n]);
            self.offset += n;
        }
        Ok((tag, Cow::Owned(body)))
    }

    async fn enqueue(&mut self) -> Result<(), CallError> {
        self.sent += 1;
        self.outgoing.push_back(ConduitRecord {
            session_id: 1,
            stream_id: self.id,
            seq: self.sent,
            kind: CONDUIT_RECORD_DATA,
            payload: std::mem::take(&mut self.pending),
            ..Default::default()
        });
        if self.outgoing.len() == BATCH {
            self.send.push(&mut self.outgoing).await?;
        }
        Ok(())
    }

    async fn append(&mut self, mut bytes: &[u8]) -> Result<(), CallError> {
        while !bytes.is_empty() {
            let n = bytes.len().min(self.limit - self.pending.len());
            self.pending.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if self.pending.len() == self.limit {
                self.enqueue().await?;
            }
        }
        Ok(())
    }

    /// Write one raw bytes variant. The stream keeps partial records until flush.
    pub async fn bytes(&mut self, tag: u8, body: &[u8]) -> Result<(), CallError> {
        let size = u32::try_from(body.len()).map_err(|_| EXHAUSTED)?;
        let mut header = [tag; HEADER];
        header[1..].copy_from_slice(&size.to_le_bytes());
        self.append(&header).await?;
        self.append(body).await
    }

    /// Write a protobuf variant without the outer oneof envelope.
    pub async fn message(&mut self, tag: u8, message: &impl Message) -> Result<(), CallError> {
        let size = message.encoded_len();
        if size + HEADER <= self.limit - self.pending.len() {
            self.pending.push(tag);
            self.pending.extend_from_slice(&(size as u32).to_le_bytes());
            message.encode_raw(&mut self.pending);
            if self.pending.len() == self.limit {
                self.enqueue().await?;
            }
            Ok(())
        } else {
            self.bytes(tag, &message.encode_to_vec()).await
        }
    }

    /// Finish the current phase, leaving the stream open for a reply.
    pub async fn flush(&mut self) -> Result<(), CallError> {
        if !self.pending.is_empty() {
            self.enqueue().await?;
        }
        if !self.outgoing.is_empty() {
            self.send.push(&mut self.outgoing).await?;
        }
        Ok(())
    }

    /// Send the final partial record and end the bundle's direction.
    pub async fn finish(mut self) -> Result<(), CallError> {
        self.flush().await?;
        self.send.close()?;
        self.id = 0;
        Ok(())
    }
}

impl Drop for DecisionStream<'_> {
    fn drop(&mut self) {
        if self.id != 0 {
            let _ = self.send.close();
        }
    }
}
