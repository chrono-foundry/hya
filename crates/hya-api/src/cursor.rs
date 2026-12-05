//! Opaque pagination cursors for list operations.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Encode a list offset into an opaque cursor string.
#[must_use]
pub fn encode_offset(offset: u64) -> String {
    URL_SAFE_NO_PAD.encode(offset.to_le_bytes())
}

/// Decode an opaque cursor into a list offset (`""` -> `0`).
pub fn decode_offset(cursor: &str) -> Result<u64, InvalidCursor> {
    if cursor.is_empty() {
        return Ok(0);
    }
    let le = URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| InvalidCursor(cursor.into()))?;
    Ok(u64::from_le_bytes(le))
}

/// A cursor string that is not a valid cursor.
#[derive(Debug)]
pub struct InvalidCursor(String);

impl std::fmt::Display for InvalidCursor {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(fmt, "invalid pagination cursor: {}", self.0)
    }
}

impl std::error::Error for InvalidCursor {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip_and_rejection() {
        assert_eq!(decode_offset("").ok(), Some(0));
        for offset in [0u64, 1, 42, u32::MAX as u64, u64::MAX] {
            assert_eq!(decode_offset(&encode_offset(offset)).ok(), Some(offset));
        }
        for bad in ["!!!", "AA", "aaaaaaaaaaaaaaa"] {
            assert!(decode_offset(bad).is_err());
        }
    }
}
