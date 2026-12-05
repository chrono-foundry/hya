//! Default session titles.

const FALLBACK_PREFIX: &str = "Untitled Session_";

/// Whether `title` is a default fallback title (`Untitled Session_YYYY-MM-DD-HH-MM`)
/// rather than one a user or a title generator chose.
#[must_use]
pub fn is_default_or_fallback_title(title: &str) -> bool {
    let Some(timestamp) = title.strip_prefix(FALLBACK_PREFIX) else {
        return false;
    };
    timestamp.len() == "YYYY-MM-DD-HH-MM".len()
        && timestamp.bytes().enumerate().all(|(idx, byte)| match idx {
            4 | 7 | 10 | 13 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_title_detector_accepts_hya_fallback_default() {
        assert!(is_default_or_fallback_title(
            "Untitled Session_2023-11-14-22-13"
        ));
        assert!(!is_default_or_fallback_title("New session - roadmap"));
    }
}
