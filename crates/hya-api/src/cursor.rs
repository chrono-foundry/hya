//! Opaque pagination cursors for list operations.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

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
    let b = URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|v| v.try_into().ok());
    b.map(u64::from_le_bytes)
        .ok_or_else(|| InvalidCursor(cursor.into()))
}
/// A cursor string that is not a valid cursor.
#[derive(Debug, thiserror::Error)]
#[error("invalid pagination cursor: {0}")]
pub struct InvalidCursor(String);
