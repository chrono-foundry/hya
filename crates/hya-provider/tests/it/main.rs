//! Integration tests for `hya-provider`, built as one binary; each module covers one area.

mod catalog;
mod conformance;
#[cfg(feature = "http-client")]
mod http_headers;
mod kinds;
mod tool_result_images;
