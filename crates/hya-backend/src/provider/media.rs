use std::borrow::Cow;

use base64::Engine as _;

use crate::provider::ProviderError;

/// Image media types every protocol accepts.
pub const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
const BASE64_CHUNK_CHARS: usize = 1_024;
const BASE64_CHUNK_BYTES: usize = BASE64_CHUNK_CHARS / 4 * 3;

/// The image as a URL a request can carry: an `http(s)` URL as is, base64
/// data as a `data:` URL.
///
/// # Errors
/// [`ProviderError`] for a media type or payload that is not a supported image.
pub fn image_url<'a>(media_type: &str, data: &'a str) -> Result<Cow<'a, str>, ProviderError> {
    match image_data(media_type, data)? {
        ImageData::Url(url) => Ok(Cow::Borrowed(url)),
        ImageData::Base64 { .. } if data.starts_with("data:") => Ok(Cow::Borrowed(data)),
        ImageData::Base64 { mime, payload } => {
            Ok(Cow::Owned(format!("data:{mime};base64,{payload}")))
        }
    }
}

/// A validated image payload.
pub enum ImageData<'a> {
    /// An `http(s)` URL, passed on as is.
    Url(&'a str),
    /// Base64 data (from a `data:` URL or raw).
    Base64 {
        /// Canonical media type.
        mime: &'static str,
        /// The base64 payload.
        payload: &'a str,
    },
}

/// Validate an image of `media_type` given as a `data:` URL, `http(s)` URL,
/// or raw base64.
///
/// # Errors
/// [`ProviderError::Incompatible`] for an unsupported type or malformed payload.
pub fn image_data<'a>(media_type: &str, data: &'a str) -> Result<ImageData<'a>, ProviderError> {
    let mime = IMAGE_MIMES
        .iter()
        .copied()
        .find(|known| known.eq_ignore_ascii_case(media_type))
        .ok_or_else(|| {
            ProviderError::Incompatible(format!(
                "provider does not support media type {media_type}"
            ))
        })?;
    if let Some(rest) = data.strip_prefix("data:") {
        let (header, payload) = rest.split_once(',').ok_or_else(|| {
            ProviderError::Incompatible("image data URL must contain a payload".to_string())
        })?;
        let declared = header.split(';').next().unwrap_or_default();
        if !declared.eq_ignore_ascii_case(mime)
            || !header
                .split(';')
                .skip(1)
                .any(|parameter| parameter.eq_ignore_ascii_case("base64"))
        {
            return Err(ProviderError::Incompatible(format!(
                "image data URL type does not match media type {media_type}"
            )));
        }
        validate_base64(payload)?;
        return Ok(ImageData::Base64 { mime, payload });
    }
    if data.starts_with("https://") || data.starts_with("http://") {
        return Ok(ImageData::Url(data));
    }
    if data.contains("://") {
        return Err(ProviderError::Incompatible(
            "image media must be a data URL, HTTP URL, or base64 payload".to_string(),
        ));
    }
    validate_base64(data)?;
    Ok(ImageData::Base64 {
        mime,
        payload: data,
    })
}

/// Decoded size of canonical base64 `data`, `None` when it is not valid base64.
#[must_use]
pub fn base64_decoded_size(data: &str) -> Option<usize> {
    let mut chunks = data.as_bytes().chunks(BASE64_CHUNK_CHARS).peekable();
    let mut scratch = [0_u8; BASE64_CHUNK_BYTES];
    let mut size = 0;
    while let Some(chunk) = chunks.next() {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode_slice(chunk, &mut scratch)
            .ok()?;
        if chunks.peek().is_some() && decoded != BASE64_CHUNK_BYTES {
            return None;
        }
        size += decoded;
    }
    Some(size)
}

fn validate_base64(data: &str) -> Result<(), ProviderError> {
    base64_decoded_size(data).map(|_| ()).ok_or_else(|| {
        ProviderError::Incompatible("image media must contain valid base64".to_string())
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn image_data_url_preserves_payload_and_rejects_mismatches() {
        let data = "data:image/png;base64,aGVsbG8=";
        assert_eq!(image_url("image/png", data).unwrap().as_ref(), data);
        assert!(image_url("image/jpeg", data).is_err());
        assert!(image_url("audio/wav", "ZGF0YQ==").is_err());
    }

    #[test]
    fn base64_padding_is_only_valid_in_the_last_chunk() {
        let invalid = format!("{}AA==AAAA", "A".repeat(1_020));
        assert!(image_url("image/png", &invalid).is_err());
        let valid = "A".repeat(1_028);
        assert_eq!(
            image_url("image/png", &valid).unwrap(),
            format!("data:image/png;base64,{valid}")
        );
    }

    #[test]
    fn raw_base64_becomes_a_data_url_without_fetching() {
        assert_eq!(
            image_url("image/png", "aGVsbG8=").unwrap().as_ref(),
            "data:image/png;base64,aGVsbG8="
        );
        assert!(image_url("image/png", "/tmp/image.png").is_err());
    }
}
