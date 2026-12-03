//! Integration tests for `hya-provider`, built as one binary; each module covers one area.

mod catalog;
mod conformance;
#[cfg(feature = "http-client")]
mod http_headers;
mod kinds;
#[cfg(feature = "http-client")]
mod perf_sse;
mod tool_result_images;
