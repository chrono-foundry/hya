//! Interfaces retained by a published source for its entire lifetime.
use super::{chat_params::ChatParamsHook, tool_hooks::HostToolHook};
use crate::tool::{
    ToolRegistry, ToolRegistrySnapshot,
    host_runtime::{HostError, NativeDriver},
};
use futures::future::BoxFuture;
use std::sync::Arc;

use hya_domain::domain::{SessionId, ToolSchema};

pub trait PushService: Send + Sync {
    fn cancel_session<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<bool, HostError>>;
    fn wait_session_idle<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<(), HostError>>;
}

pub trait RuntimeSourceOwner: Send + Sync {
    fn chat_params_hook(&self) -> Option<&dyn ChatParamsHook> {
        None
    }
    fn tool_hooks(&self) -> Option<Arc<[HostToolHook]>> {
        None
    }
    /// Add the native tools for whose names this source `serves` the calls.
    /// Each one replaces a tool registered under the same name.
    fn register_native_tools(
        &self,
        _registry: &ToolRegistry,
        _serves: &dyn Fn(&str) -> bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn native_tools(&self) -> Option<&ToolRegistrySnapshot> {
        None
    }
    /// The tools that the kernel runs itself. Only the Host source has any.
    fn kernel_tools(&self) -> &[ToolSchema] {
        &[]
    }
    fn push_services(&self) -> Vec<Arc<dyn PushService>> {
        Vec::new()
    }
    fn drivers(&self) -> &[Arc<dyn NativeDriver>] {
        &[]
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
impl RuntimeSourceOwner for () {}
