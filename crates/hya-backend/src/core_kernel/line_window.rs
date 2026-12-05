//! Streaming UTF-8 line pagination for filesystem tools.

use std::io::{self, BufRead};
use std::ops::Range;

use memchr::memchr_iter;
use tokio_util::sync::CancellationToken;

/// Buffer size for regular-file scans.
pub(crate) const BUFFER_BYTES: usize = 64 * 1024;

/// A prefix of the requested LF-delimited line range, with the full line count.
pub(crate) struct LineWindow {
    /// Retained UTF-8, including any original line separators.
    pub text: String,
    /// Exact line count, including a final unterminated line.
    pub total_lines: usize,
}

/// Collect at most `max_bytes` of a zero-based half-open line range, including
/// its original separators. The entire input is UTF-8 validated and counted.
/// An incomplete UTF-8 character at the retained boundary is dropped.
///
/// # Errors
/// Returns a read error, invalid UTF-8, or `Interrupted` on cancellation.
pub(crate) fn read_line_window(
    reader: &mut impl BufRead,
    lines: Range<usize>,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> io::Result<LineWindow> {
    let mut retained = Vec::new();
    let mut total_lines = 0;
    let mut unterminated = false;
    let mut carry = [0; 4];
    let mut pending = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "read cancelled"));
        }
        let chunk = reader.fill_buf()?;
        let Some(&last) = chunk.last() else { break };
        unterminated = last != b'\n';

        // Complete a character split across buffer fills before checking the rest.
        let mut rest = chunk;
        if pending != 0 {
            while pending < carry.len() && !rest.is_empty() {
                carry[pending] = rest[0];
                pending += 1;
                rest = &rest[1..];
                match std::str::from_utf8(&carry[..pending]) {
                    Ok(_) => {
                        pending = 0;
                        break;
                    }
                    Err(error) if error.error_len().is_none() => {}
                    Err(_) => return Err(invalid_utf8()),
                }
            }
        }
        if let Err(error) = std::str::from_utf8(rest) {
            if error.error_len().is_some() {
                return Err(invalid_utf8());
            }
            let tail = &rest[error.valid_up_to()..];
            pending = tail.len();
            carry[..pending].copy_from_slice(tail);
        }

        let newlines = memchr_iter(b'\n', chunk);
        let next_line = total_lines + newlines.clone().count();
        if total_lines < lines.end
            && next_line >= lines.start
            && retained.len() < max_bytes
            && !lines.is_empty()
        {
            let mut newlines = newlines;
            let start = if total_lines >= lines.start {
                0
            } else {
                newlines
                    .nth(lines.start - total_lines - 1)
                    .unwrap_or_else(|| unreachable!("delimiter was counted"))
                    + 1
            };
            let end = newlines
                .nth(lines.end - total_lines.max(lines.start) - 1)
                .map_or(chunk.len(), |index| index + 1);
            let end = end.min(start.saturating_add(max_bytes - retained.len()));
            retained.extend_from_slice(&chunk[start..end]);
        }
        total_lines = next_line;
        let consumed = chunk.len();
        reader.consume(consumed);
    }
    if pending != 0 {
        return Err(invalid_utf8());
    }
    if let Err(error) = std::str::from_utf8(&retained) {
        retained.truncate(error.valid_up_to());
    }
    Ok(LineWindow {
        text: String::from_utf8(retained).map_err(|_| invalid_utf8())?,
        total_lines: total_lines + usize::from(unterminated),
    })
}

fn invalid_utf8() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    )
}
