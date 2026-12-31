//! Host-side native ABI v3 loading, negotiation, dispatch and teardown.
#![recursion_limit = "256"]

pub mod tool_loader;

pub(crate) use hya_domain::domain::bundle;
pub(crate) use hya_session::store;
pub(crate) use hya_tool_runtime::tool;
pub(crate) use hya_version as version;

#[cfg(test)]
#[path = "../../../tests/fixtures/tool_schema.rs"]
mod fixtures;

#[cfg(test)]
#[path = "../../../tests/fixtures/permission_gate.rs"]
mod permission_gate;
