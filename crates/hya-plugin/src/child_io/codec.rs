//! Shared bounded NDJSON framing for MCP and native plugins.
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
/// Failure while reading or writing an NDJSON frame.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// An underlying read, write or flush failed.
    #[error("io: {0}")]
    Io(String),
    /// JSON serialization failed.
    #[error("json: {0}")]
    Json(String),
    /// The connection writer stopped.
    #[error("stdio writer closed")]
    Closed,
    /// The bounded priority reply lane is full.
    #[error("stdio reply queue full")]
    ReplyQueueFull,
    /// Input exceeded the applicable byte limit.
    #[error("line exceeded {limit} bytes")]
    OversizedLine {
        /// Byte ceiling including the newline.
        limit: usize,
        /// Numeric JSON-RPC response ID, if present.
        id: Option<u64>,
    },
}

/// Maximum ordinary line length, including the newline (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Read one line at the ordinary byte limit.
pub async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
) -> Result<usize, FrameError> {
    read_line_with_limit(reader, buf, || MAX_LINE_BYTES).await
}

/// Read one line without retaining bytes past the ceiling. Drain an oversized
/// line through its delimiter and recover its response ID for the caller.
pub async fn read_line_with_limit<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max_limit: impl Fn() -> usize,
) -> Result<usize, FrameError> {
    buf.clear();
    let mut oversized = None::<ResponseId>;
    let mut limit = MAX_LINE_BYTES;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| FrameError::Io(error.to_string()))?;
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if oversized.is_none() && buf.len() + take > limit {
            limit = max_limit();
        }
        if let Some(scan) = &mut oversized {
            scan.feed(&available[..take]);
        } else if buf.len() + take > limit {
            let mut scan = ResponseId::default();
            scan.feed(buf);
            scan.feed(&available[..take]);
            buf.clear();
            buf.shrink_to_fit();
            oversized = Some(scan);
        } else {
            buf.extend_from_slice(&available[..take]);
        }
        reader.consume(take);
        if take == 0 || newline.is_some() {
            return match oversized {
                Some(scan) => Err(FrameError::OversizedLine {
                    limit,
                    id: scan.id(),
                }),
                None => Ok(buf.len()),
            };
        }
    }
}

/// Extract a response ID without materializing any of its JSON payload.
#[must_use]
pub fn response_id(line: &[u8]) -> Option<u64> {
    let mut scan = ResponseId::default();
    scan.feed(line);
    scan.id()
}

#[derive(Default, PartialEq)]
enum Field {
    #[default]
    Other,
    Id,
    Method,
}

/// A depth-one lexer. Only a candidate property name or numeric ID needs
/// storage. Even those tokens have a fixed bound (including escaped keys).
#[derive(Default)]
struct ResponseId {
    depth: usize,
    in_string: bool,
    escape: bool,
    key: bool,
    field: Field,
    token: Vec<u8>,
    id: Option<u64>,
    has_id: bool,
    has_method: bool,
    reading_id: bool,
    id_ended: bool,
    root_object: bool,
    finished: bool,
}

impl ResponseId {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.finished {
                break;
            }
            if self.in_string {
                if self.key && self.token.len() <= 44 {
                    self.token.push(byte);
                }
                if self.escape {
                    self.escape = false;
                } else if byte == b'\\' {
                    self.escape = true;
                } else if byte == b'"' {
                    self.in_string = false;
                    if self.key {
                        self.field = match serde_json::from_slice::<String>(&self.token).as_deref()
                        {
                            Ok("id") => Field::Id,
                            Ok("method") => Field::Method,
                            _ => Field::Other,
                        };
                        self.key = false;
                    }
                }
                continue;
            }
            if self.reading_id {
                match byte {
                    b',' | b'}' => self.id = serde_json::from_slice(&self.token).ok(),
                    byte if byte.is_ascii_whitespace() => {
                        self.id_ended = !self.token.is_empty();
                        continue;
                    }
                    b'0'..=b'9' if !self.id_ended => {
                        if self.token.len() <= 20 {
                            self.token.push(byte);
                        }
                        continue;
                    }
                    _ => {}
                }
                self.reading_id = false;
            }
            match byte {
                b'{' | b'[' => {
                    if self.depth == 0 {
                        self.root_object = byte == b'{';
                        self.key = self.root_object;
                    }
                    self.depth += 1;
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    self.finished = self.depth == 0;
                }
                b',' if self.depth == 1 && self.root_object => self.key = true,
                b'"' => {
                    self.in_string = true;
                    if self.key {
                        self.token.clear();
                        self.token.push(byte);
                    }
                }
                b':' if self.depth == 1 && self.root_object => {
                    match std::mem::take(&mut self.field) {
                        Field::Id if !self.has_id => {
                            self.has_id = true;
                            self.reading_id = true;
                            self.token.clear();
                        }
                        Field::Id | Field::Method => self.has_method = true,
                        Field::Other => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn id(&self) -> Option<u64> {
        if self.finished && !self.has_method {
            self.id
        } else {
            None
        }
    }
}

pub(crate) fn encode_frame(frame: &impl Serialize) -> Result<Vec<u8>, FrameError> {
    let mut line = serde_json::to_vec(frame).map_err(|e| FrameError::Json(e.to_string()))?;
    line.push(b'\n');
    Ok(line)
}

/// Serialize, write and flush one JSON frame followed by a newline.
///
/// # Errors
/// Returns a serialization or I/O error.
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    frame: &T,
) -> Result<(), FrameError> {
    let line = encode_frame(frame)?;
    writer
        .write_all(&line)
        .await
        .map_err(|e| FrameError::Io(e.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|e| FrameError::Io(e.to_string()))?;
    Ok(())
}
