//! Integration tests for `hya-bundle`, built as one binary across six cohesive modules
//! (plus `support`, the shared package encoding).

mod catalog_apis;
mod composition;
mod first_party;
mod packaging;
mod prepare;
mod support;
mod validation;
