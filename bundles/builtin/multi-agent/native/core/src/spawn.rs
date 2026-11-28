//! Spawning members: the `task` tool and its request parsing.

/// Longest handle prefix.
pub const HANDLE_PREFIX_MAX_LEN: usize = 32;

/// Handle prefix for an agent id: lowercase ASCII alphanumerics, every
/// other run collapsed to one `-`, trimmed, capped at
/// [`HANDLE_PREFIX_MAX_LEN`]; `agent` when nothing is left.
#[must_use]
pub fn sanitize_handle_prefix(raw: &str) -> String {
    let mut prefix = String::new();
    for ch in raw.trim().chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            prefix.push(ch);
        } else if !prefix.is_empty() && !prefix.ends_with('-') {
            prefix.push('-');
        }
    }
    prefix.truncate(HANDLE_PREFIX_MAX_LEN);
    let prefix = prefix.trim_matches('-');
    if prefix.is_empty() {
        "agent".to_owned()
    } else {
        prefix.to_owned()
    }
}
