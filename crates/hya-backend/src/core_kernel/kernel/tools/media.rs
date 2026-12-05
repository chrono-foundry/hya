//! Image attachment helpers shared by the bare and full read tools.

use std::io::Cursor;

use serde_json::json;
use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};

use crate::tool::MAX_CODING_ATTACHMENT_BYTES;

/// Identify a supported image by its file signature and return its MIME type.
#[must_use]
pub(super) fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// Largest image file whose one-entry attachment array fits the tool-result budget.
#[must_use]
pub(super) fn max_image_attachment_bytes(mime: &str) -> usize {
    let empty = json!([{"type": "file", "mime": mime, "url": format!("data:{mime};base64,")}]);
    let base64 = MAX_CODING_ATTACHMENT_BYTES.saturating_sub(empty.to_string().len());
    // Padded base64 uses four bytes for every three bytes of file data.
    base64 / 4 * 3
}

/// Largest decoded pixel buffer; the default allocation limit of the `image`
/// crate this replaced, so a small file cannot claim gigabytes of pixels.
const MAX_DECODED_IMAGE_BYTES: usize = 512 * 1024 * 1024;

/// Fully decode `bytes` (the first frame of an animation) as the image type
/// `mime` that [`sniff_image_mime`] returned, so a malformed file is never
/// attached. The error is the decoder's message.
pub(super) fn decode_image(mime: &str, bytes: &[u8]) -> Result<(), String> {
    fn pixels(size: Option<usize>) -> Result<usize, String> {
        match size {
            Some(size) if size <= MAX_DECODED_IMAGE_BYTES => Ok(size),
            _ => Err(format!(
                "decoded image is larger than {MAX_DECODED_IMAGE_BYTES} bytes"
            )),
        }
    }
    match mime {
        "image/png" => {
            let limits = png::Limits {
                bytes: MAX_DECODED_IMAGE_BYTES,
            };
            let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
            decoder.set_transformations(png::Transformations::EXPAND);
            let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
            let mut buf = vec![0; pixels(reader.output_buffer_size())?];
            reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
        }
        "image/jpeg" => {
            let options = DecoderOptions::default()
                .set_strict_mode(false)
                .set_max_width(usize::MAX)
                .set_max_height(usize::MAX);
            let mut decoder = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), options);
            decoder.decode_headers().map_err(|e| e.to_string())?;
            // Grey and alpha JPEGs keep their channel count; others decode to RGB.
            if let Some(
                space @ (ColorSpace::RGB | ColorSpace::RGBA | ColorSpace::Luma | ColorSpace::LumaA),
            ) = decoder.input_colorspace()
            {
                decoder.set_options(options.jpeg_set_out_colorspace(space));
            }
            let mut buf = vec![0; pixels(decoder.output_buffer_size())?];
            decoder.decode_into(&mut buf).map_err(|e| e.to_string())?;
        }
        "image/gif" => {
            let mut options = gif::DecodeOptions::new();
            options.set_color_output(gif::ColorOutput::RGBA);
            let mut decoder = options.read_info(bytes).map_err(|e| e.to_string())?;
            pixels(Some(
                usize::from(decoder.width()) * usize::from(decoder.height()) * 4,
            ))?;
            if decoder
                .read_next_frame()
                .map_err(|e| e.to_string())?
                .is_none()
            {
                return Err("no image frame".to_owned());
            }
        }
        "image/webp" => {
            let mut decoder =
                image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            let mut buf = vec![0; pixels(decoder.output_buffer_size())?];
            decoder.read_image(&mut buf).map_err(|e| e.to_string())?;
        }
        _ => unreachable!("sniff_image_mime returned {mime}"),
    }
    Ok(())
}
