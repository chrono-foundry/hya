//! Integration tests for `hya-bundle`, built as one binary across six cohesive modules
//! (plus `support`, the shared package encoding).

mod catalog_apis;
mod composition;
mod packaging;
mod prepare;
mod support;
mod validation;

mod prepared_only_runtime;
