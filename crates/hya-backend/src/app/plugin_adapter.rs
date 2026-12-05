//! Adapts plugin process handles to the runtime engine's interfaces.

use futures::future::BoxFuture;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::engine::{
    BundleApiProvider, BundleApiReply, BundleApiRequest, HostSessionReads, RuntimeSourceOwner,
    UsageScope,
};
use crate::plugin::messages::ApiRequestParams;
use crate::plugin::{PluginHost, PreparedPlugin, SessionUsageReader, SessionUsageScope};
use crate::tool::{NamedTool, Tool, ToolCtx, ToolError, ToolResultPolicy};
use hya_native_v3_wire::domain::{ToolCallId, ToolSchema};
use serde_json::Value;

mod hooks;
pub(crate) mod source;

/// Engine hook, bundle API, and source ownership adapters over an ordered plugin host.
#[derive(Clone)]
pub struct PluginHostAdapter {
    host: Arc<PluginHost>,
    plugins: Vec<PreparedPlugin>,
    points: Vec<crate::engine::HookPoint>,
    declared: Vec<String>,
    pub(crate) tool_hooks: Arc<[crate::engine::hooks::HostToolHook]>,
}

impl PluginHostAdapter {
    /// Retain the host and its ordered plugin handles for an engine view.
    #[must_use]
    pub fn new(host: Arc<PluginHost>) -> Self {
        let plugins = host.prepared_plugins();
        let (points, declared) = Self::registered_points(&plugins);
        let tool_hooks = Self::registered_tool_hooks(&plugins);
        Self {
            host,
            plugins,
            points,
            declared,
            tool_hooks,
        }
    }

    pub(crate) fn named_tool(self: &Arc<Self>, name: String, tool: Arc<dyn Tool>) -> Arc<dyn Tool> {
        Arc::new(PluginSourceTool {
            _owner: self.clone(),
            inner: NamedTool::new(name, tool),
        })
    }
}

impl BundleApiProvider for PluginHostAdapter {
    fn request<'a>(
        &'a self,
        request: BundleApiRequest,
    ) -> BoxFuture<'a, Result<BundleApiReply, String>> {
        Box::pin(async move {
            let result = self
                .host
                .request_api(ApiRequestParams {
                    api: request.api,
                    method: request.method.as_str().to_string(),
                    path: request.path,
                    path_params: request.path_params,
                    query: request.query,
                    body: request.body,
                    session: request.session,
                    call: ToolCallId::new(),
                    host_capability: String::new(),
                })
                .await?;
            Ok(BundleApiReply {
                status: result.status,
                body: result.body,
            })
        })
    }
}

impl RuntimeSourceOwner for PluginHostAdapter {
    fn tool_hooks(&self) -> Option<Arc<[crate::engine::hooks::HostToolHook]>> {
        Some(self.tool_hooks.clone())
    }

    fn chat_params_hook(&self) -> Option<&dyn crate::engine::hooks::ChatParamsHook> {
        Some(self)
    }

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if let Err(error) = self.host.shutdown().await {
                tracing::warn!(%error, "stop plugin connection");
            }
        })
    }
}

struct PluginSourceTool {
    // A tool can outlive its source snapshot. Keep that source discoverable for shutdown.
    _owner: Arc<PluginHostAdapter>,
    inner: NamedTool,
}

impl Tool for PluginSourceTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn schema(&self) -> ToolSchema {
        self.inner.schema()
    }

    fn result_policy(&self) -> ToolResultPolicy {
        self.inner.result_policy()
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { self.inner.execute(ctx, input).await })
    }
}

/// Give a bundle process read-only usage reporting for the session on its lease.
#[must_use]
pub fn session_usage_reader(reads: Arc<dyn HostSessionReads>) -> SessionUsageReader {
    Arc::new(move |session, scope| {
        let reads = reads.clone();
        Box::pin(async move {
            let scope = match scope {
                SessionUsageScope::Session => UsageScope::Session,
                SessionUsageScope::Tree => UsageScope::Tree,
                SessionUsageScope::Root => UsageScope::Root,
            };
            let report = reads
                .session_usage(session, scope)
                .await
                .map_err(|error| error.to_string())?;
            serde_json::to_value(report).map_err(|error| error.to_string())
        })
    })
}
