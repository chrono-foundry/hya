//! Script checking and sandbox execution behind the common tool contract.
#![recursion_limit = "256"]
pub mod code_mode;
pub(crate) use hya_tool_runtime::tool;

#[cfg(test)]
#[path = "../../../tests/fixtures/permission_gate.rs"]
mod permission_gate;
