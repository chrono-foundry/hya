use std::collections::BTreeMap;
use std::sync::Arc;

use crate::engine::{RuntimeSourceExport, RuntimeSourceOwner};
use crate::plugin::mcp::{McpExposure, McpServerConfig, McpToolExport, PreparedMcpServer};
use crate::tool::{ToolNamespace, ToolPermission};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::app::runtime_reconcile::{
    PreparedFailure, PreparedResult, PreparedSource, SourceId, update_bytes,
};

pub(crate) fn normalize_mcp(mut spec: McpServerConfig) -> McpServerConfig {
    spec.enabled = Some(spec.enabled != Some(false));
    spec.env = Some(spec.env.unwrap_or_default());
    spec.timeout_ms = Some(
        spec.timeout_ms
            .unwrap_or(crate::plugin::mcp::client::DEFAULT_CALL_TIMEOUT.as_millis() as u64),
    );
    spec.transport = Some(match (spec.url.is_some(), spec.transport.as_deref()) {
        (false, _) => "stdio".to_string(),
        (true, None | Some("http" | "streamable_http")) => "http".to_string(),
        (true, Some(value)) => value.to_string(),
    });
    spec
}

pub(crate) async fn prepare(id: SourceId, mut config: McpServerConfig) -> PreparedResult {
    for value in config.env.iter_mut().flat_map(|env| env.values_mut()) {
        match crate::app::config::resolve_secret(value) {
            Ok(resolved) => *value = resolved,
            Err(error) => {
                return PreparedFailure::new(id, format!("MCP_ENV_FAILED: {error:#}")).into();
            }
        }
    }
    match crate::plugin::mcp::prepare(id.configured_id().to_string(), config.clone()).await {
        Ok(server) => PreparedResult::Ready(prepared_mcp_source(id, &config, server)),
        Err(error) => PreparedResult::Failed(PreparedFailure::new(
            id,
            format!("MCP_START_FAILED: {error}"),
        )),
    }
}

struct McpSourceOwner(PreparedMcpServer);
impl RuntimeSourceOwner for McpSourceOwner {
    fn shutdown(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.shutdown())
    }
}

fn prepared_mcp_source(
    id: SourceId,
    config: &McpServerConfig,
    server: PreparedMcpServer,
) -> PreparedSource {
    let tools = server.tools_with_effects();
    let resources = server.resources();
    let prefix = format!("mcp__{}__", server.name());
    let namespace = Arc::new(ToolNamespace {
        name: format!("mcp__{}", server.name()),
        description: config.description.clone(),
        instructions: server.instructions().map(str::to_owned),
    });
    let declaration_digest = digest_mcp_declaration(tools, &resources, config, &namespace);
    let exports = tools
        .iter()
        .filter_map(|(tool, effects)| {
            let name = tool.name();
            let exposure = config.exposure_of(name.strip_prefix(&prefix).unwrap_or(name));
            (exposure != McpExposure::Hidden).then(|| {
                RuntimeSourceExport::tool(name, name, Vec::new(), tool.clone(), ToolPermission::Mcp)
                    .with_effect_selector(effects.clone())
                    .with_code_only(exposure == McpExposure::Code)
                    .with_namespace(Some(namespace.clone()))
            })
        })
        .collect();
    let owner = Arc::new(McpSourceOwner(server));
    PreparedSource::new(id, declaration_digest, owner, exports).with_resources(resources)
}

fn digest_mcp_declaration(
    tools: &[McpToolExport],
    resources: &BTreeMap<String, Value>,
    config: &McpServerConfig,
    namespace: &ToolNamespace,
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"hya:mcp-declaration:v2\0");
    for part in [
        serde_json::to_vec(namespace),
        serde_json::to_vec(&(config.exposure, &config.tool_exposure)),
    ]
    .into_iter()
    .flatten()
    {
        update_bytes(&mut digest, &part);
    }
    for (tool, effects) in tools {
        if let Ok(schema) = serde_json::to_vec(&tool.schema()) {
            update_bytes(&mut digest, &schema);
        }
        if let Some(effects) = effects
            && let Ok(encoded) = serde_json::to_vec(effects)
        {
            update_bytes(&mut digest, &encoded);
        }
    }
    if let Ok(encoded) = serde_json::to_vec(resources) {
        update_bytes(&mut digest, &encoded);
    }
    digest.finalize().into()
}
