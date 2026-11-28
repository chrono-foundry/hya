//! Default session titles.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const FALLBACK_PREFIX: &str = "Untitled Session_";
const COMPAT_ROOT_PREFIX: &str = "New session - ";
const COMPAT_CHILD_PREFIX: &str = "Child session - ";

/// Whether `title` is a default title rather than one a user or a title
/// generator chose: `Untitled Session_YYYY-MM-DD-HH-MM`, or the compat
/// `New session - <RFC 3339>` / `Child session - <RFC 3339>`.
#[must_use]
pub fn is_default_or_fallback_title(title: &str) -> bool {
    is_hya_fallback_title(title)
        || has_compat_timestamp_prefix(title, COMPAT_ROOT_PREFIX)
        || has_compat_timestamp_prefix(title, COMPAT_CHILD_PREFIX)
}

fn is_hya_fallback_title(title: &str) -> bool {
    let Some(timestamp) = title.strip_prefix(FALLBACK_PREFIX) else {
        return false;
    };
    timestamp.len() == "YYYY-MM-DD-HH-MM".len()
        && timestamp.bytes().enumerate().all(|(idx, byte)| match idx {
            4 | 7 | 10 | 13 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

fn has_compat_timestamp_prefix(title: &str, prefix: &str) -> bool {
    title
        .strip_prefix(prefix)
        .is_some_and(|timestamp| OffsetDateTime::parse(timestamp, &Rfc3339).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_title_detector_accepts_hya_and_compat_defaults() {
        assert!(is_default_or_fallback_title(
            "Untitled Session_2023-11-14-22-13"
        ));
        assert!(is_default_or_fallback_title(
            "New session - 2026-06-28T12:34:56.789Z"
        ));
        assert!(is_default_or_fallback_title(
            "Child session - 2026-06-28T12:34:56Z"
        ));
        assert!(!is_default_or_fallback_title("New session - roadmap"));
    }
}
