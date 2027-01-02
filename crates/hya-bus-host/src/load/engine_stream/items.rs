//! A logical item has a one-byte field number and a four-byte little-endian
//! body size. DATA records can end anywhere, including inside this header.
use super::{BATCH, Records};
use crate::hya_bus::Error;
use crate::load::process_bus::STATUS_INTERNAL;

const HEADER: usize = 5;

/// The peer ended or answered when neither was due. A Native worker that fails
/// can only drop its stream, so a bare end counts as an execution failure.
fn early_end(record: Option<Vec<u8>>) -> Error {
    match record {
        None => Error::Provider(STATUS_INTERNAL),
        Some(_) => Error::BadReply,
    }
}

/// One exchange. A phase boundary flushes any partial record without closing
/// the request direction, so a provider can ask for a follow-up.
pub struct Items<'a> {
    records: Records<'a>,
    sending: Vec<u8>,
    received: Vec<u8>,
    offset: usize,
    split: Vec<u8>,
}

impl<'a> Items<'a> {
    pub fn new(records: Records<'a>) -> Self {
        Self {
            records,
            sending: Vec::new(),
            received: Vec::new(),
            offset: 0,
            split: Vec::new(),
        }
    }

    fn header(tag: u8, len: usize) -> Result<[u8; HEADER], Error> {
        let mut header = [tag; HEADER];
        header[1..].copy_from_slice(&u32::try_from(len).map_err(|_| Error::Limit)?.to_le_bytes());
        Ok(header)
    }

    /// Encode a small protobuf directly into the outgoing record. Large
    /// strings and attachments travel separately through `bytes`.
    pub async fn encode(
        &mut self,
        tag: u8,
        len: usize,
        encode: impl FnOnce(&mut Vec<u8>),
    ) -> Result<(), Error> {
        let header = Self::header(tag, len)?;
        let cap = self.records.writer.record_bytes();
        if HEADER + len <= cap - self.sending.len() {
            self.sending.extend_from_slice(&header);
            let start = self.sending.len();
            encode(&mut self.sending);
            debug_assert_eq!(self.sending.len() - start, len);
            if self.sending.len() == cap {
                self.flush().await?;
            }
        } else {
            let mut body = Vec::with_capacity(len);
            encode(&mut body);
            debug_assert_eq!(body.len(), len);
            self.append(&header).await?;
            self.append(&body).await?;
        }
        Ok(())
    }

    pub async fn bytes(&mut self, tag: u8, body: &[u8]) -> Result<(), Error> {
        self.append(&Self::header(tag, body.len())?).await?;
        self.append(body).await
    }

    /// One protobuf item assembled from borrowed fields. Only records
    /// currently being sent need a contiguous allocation.
    pub async fn segments<'b>(
        &mut self,
        tag: u8,
        len: usize,
        parts: impl IntoIterator<Item = &'b [u8]>,
    ) -> Result<(), Error> {
        self.append(&Self::header(tag, len)?).await?;
        let mut written = 0;
        for part in parts {
            written += part.len();
            self.append(part).await?;
        }
        debug_assert_eq!(written, len);
        Ok(())
    }

    async fn append(&mut self, mut data: &[u8]) -> Result<(), Error> {
        let cap = self.records.writer.record_bytes();
        if !self.sending.is_empty() {
            let n = data.len().min(cap - self.sending.len());
            self.sending.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.sending.len() == cap {
                self.flush().await?;
            }
        }
        while data.len() >= cap {
            let n = (data.len() / cap).min(BATCH) * cap;
            self.transmit(data[..n].chunks_exact(cap).map(<[u8]>::to_vec))
                .await?;
            data = &data[n..];
        }
        self.sending.extend_from_slice(data);
        Ok(())
    }

    async fn transmit(
        &mut self,
        frames: impl ExactSizeIterator<Item = Vec<u8>> + Send,
    ) -> Result<(), Error> {
        let records = &mut self.records;
        // A decision during an incomplete upload cannot belong to this phase.
        // Observe it while blocked on credit, even if the peer stopped reading.
        tokio::select! {
            biased;
            sent = records.writer.send(frames) => sent,
            early = records.reader.recv() => Err(early_end(early?)),
        }
    }

    pub async fn flush(&mut self) -> Result<(), Error> {
        if !self.sending.is_empty() {
            let data = std::mem::take(&mut self.sending);
            self.transmit(std::iter::once(data)).await?;
        }
        Ok(())
    }

    async fn refill(&mut self) -> Result<bool, Error> {
        if self.offset < self.received.len() {
            return Ok(true);
        }
        let Some(data) = self.records.reader.recv().await? else {
            return Ok(false);
        };
        if data.is_empty() {
            return Err(Error::BadReply);
        }
        self.received = data;
        self.offset = 0;
        Ok(true)
    }

    /// Borrow a contiguous reply until the next read. A split body grows
    /// only as actual bytes arrive. Never reserve based on the peer's length.
    pub async fn read(&mut self) -> Result<(u8, &[u8]), Error> {
        let mut header = [0; HEADER];
        let mut filled = 0;
        while filled < HEADER {
            if !self.refill().await? {
                return Err(if filled == 0 {
                    early_end(None)
                } else {
                    Error::BadReply
                });
            }
            let n = (self.received.len() - self.offset).min(HEADER - filled);
            header[filled..filled + n]
                .copy_from_slice(&self.received[self.offset..self.offset + n]);
            self.offset += n;
            filled += n;
        }
        let [tag, a, b, c, d] = header;
        if tag == 0 {
            return Err(Error::BadReply);
        }
        let size = u32::from_le_bytes([a, b, c, d]) as usize;
        let available = self.received.len() - self.offset;
        if size <= available {
            let start = self.offset;
            self.offset += size;
            return Ok((tag, &self.received[start..self.offset]));
        }
        if size - available > self.records.reader.remaining() {
            return Err(Error::Limit);
        }
        self.split.clear();
        while self.split.len() < size {
            if !self.refill().await? {
                return Err(Error::BadReply);
            }
            let n = (size - self.split.len()).min(self.received.len() - self.offset);
            self.split
                .extend_from_slice(&self.received[self.offset..self.offset + n]);
            self.offset += n;
        }
        Ok((tag, &self.split))
    }

    /// A request for more input ends the peer's phase. No result or second
    /// request can already be waiting before the host supplies that input.
    pub fn resume_upload(&mut self) -> Result<(), Error> {
        use futures::FutureExt as _;
        if self.offset != self.received.len() {
            return Err(Error::BadReply);
        }
        if let Some(early) = self.records.reader.recv().now_or_never() {
            return Err(early_end(early?));
        }
        Ok(())
    }

    /// The business layer has accepted one terminal item. Require EOF and
    /// reject any bytes left in this record or any subsequent record.
    pub async fn finish(mut self) -> Result<(), Error> {
        if self.offset != self.received.len() {
            return Err(Error::BadReply);
        }
        self.records.writer.end().await?;
        if self.records.reader.recv().await?.is_some() {
            return Err(Error::BadReply);
        }
        Ok(())
    }
}
