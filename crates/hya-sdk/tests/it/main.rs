//! Integration tests for `hya-sdk`, built as one binary; each module covers one area.

#[path = "../../../../tests/fixtures/catalogs.rs"]
mod fixture_catalogs;

mod transport;
mod v2_client_projects;
mod v2_sdk;
