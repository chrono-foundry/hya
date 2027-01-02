//! Session engine and core kernel tools for `hya`.
#![recursion_limit = "256"]

extern crate self as hya_engine;

pub mod core_kernel;
pub mod engine;
pub mod jobs;
pub mod modules;
pub mod permission;

pub(crate) use hya_bus_host::bundle;
pub(crate) use hya_model::provider;
pub mod storage;
mod text;
#[cfg(not(test))]
pub(crate) use hya_session::store;
#[cfg(test)]
pub(crate) mod store {
    pub use hya_session::store::*;
    pub use hya_store::store::{ExitDrainReport, SessionStore, WriteQueueConfig};
}
pub(crate) use hya_tool_api::tool;

#[cfg(test)]
#[path = "../../../tests/fixtures/fake_provider.rs"]
pub(crate) mod provider_test_support;
#[cfg(test)]
#[path = "../../../tests/fixtures/tool_schema.rs"]
mod tool_schema;

#[cfg(test)]
#[path = "../../../tests/fixtures/events.rs"]
mod events;
