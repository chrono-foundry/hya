//! Executable standard tools for hosts opting into local tools.
pub mod tools;
pub(crate) use hya_tool_runtime::tool;
#[cfg(test)]
mod test_alloc;

#[cfg(test)]
#[path = "../../../tests/fixtures/permission_gate.rs"]
mod permission_gate;
