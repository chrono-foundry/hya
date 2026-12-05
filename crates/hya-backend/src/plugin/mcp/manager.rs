//! MCP server configuration, preparation and connection status.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::tool::Tool;
use serde::{Deserialize, Serialize};

use crate::plugin::mcp::bridge::McpTool;
use crate::plugin::mcp::client::{ChildGuard, DEFAULT_CALL_TIMEOUT, McpClient, McpError};
use crate::plugin::mcp::protocol::ToolsListResult;
use crate::plugin::mcp::resource::{ResourceMap, load as load_resources};

use crate::tool::effects::EffectSelector;

/// User/config entry for one named MCP server (from `mcp:` in hya config).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Argv to spawn (`command[0]` is the program); empty is invalid at connect.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extra environment variables for the child process.
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    /// HTTP(S) endpoint for remote servers. When set, `command` is ignored and
    /// the transport is Streamable HTTP unless `transport` says otherwise.
    #[serde(default)]
    pub url: Option<String>,
    /// Transport selection for `url` servers: `"http"` (Streamable HTTP,
    /// default), `"sse"` (classic HTTP+SSE), or `"stdio"` (default with `command`).
    #[serde(default)]
    pub transport: Option<String>,
    /// When `Some(false)`, the server is marked disabled and never spawned.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Per-call timeout in milliseconds; defaults to [`crate::plugin::mcp::client::DEFAULT_CALL_TIMEOUT`].
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// One-line summary of the server's tools, shown with its namespace.
    #[serde(default)]
    pub description: Option<String>,
    /// How the server's tools reach the model; [`McpExposure::Code`] when unset.
    #[serde(default)]
    pub exposure: Option<McpExposure>,
    /// Exposure of single tools, keyed by the name the server lists or by a
    /// pattern in which `*` matches any characters.
    #[serde(default)]
    pub tool_exposure: Option<BTreeMap<String, McpExposure>>,
}

/// How an MCP tool reaches the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpExposure {
    /// Offered to the model.
    Direct,
    /// Called from Code Mode scripts, and offered to the model only where
    /// no Code Mode tool is.
    #[default]
    Code,
    /// Not registered.
    Hidden,
}

impl McpServerConfig {
    /// The exposure of the tool the server lists as `tool`: its own entry in
    /// `tool_exposure`, else the longest matching pattern, else `exposure`.
    #[must_use]
    pub fn exposure_of(&self, tool: &str) -> McpExposure {
        let entries = self.tool_exposure.iter().flatten();
        let exact = self.tool_exposure.as_ref().and_then(|map| map.get(tool));
        exact
            .or_else(|| {
                entries
                    .filter(|(pattern, _)| pattern.contains('*') && matches(pattern, tool))
                    .max_by_key(|(pattern, _)| pattern.len())
                    .map(|(_, exposure)| exposure)
            })
            .copied()
            .or(self.exposure)
            .unwrap_or_default()
    }
}

/// Whether `name` matches `pattern`, where `*` matches any characters.
fn matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts = parts.collect::<Vec<_>>();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Connection state for one configured server name (HTTP/TUI status surface).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum McpStatus {
    /// Handshake not finished yet (listen-before-connect path).
    Connecting,
    /// Initialize + tools/list succeeded; tools are registered.
    Connected,
    /// Config has `enabled: false`; no process started.
    Disabled,
    /// Spawn or handshake failed.
    Failed {
        /// Error text for operators/UI.
        error: String,
    },
    /// Reserved for OAuth-style servers that need user auth (not used by stdio prepare today).
    NeedsAuth,
    /// Reserved for registration-required servers.
    NeedsClientRegistration {
        /// Error text explaining the registration failure.
        error: String,
    },
}

/// A tool with the scheduling metadata advertised by its server.
pub type McpToolExport = (Arc<dyn Tool>, Option<EffectSelector>);

/// One connected MCP server: live client (stdio child or HTTP), namespaced
/// tools, and best-effort resources.
///
/// Holds the `ChildGuard` (stdio only) so the process stays up while tools are
/// in use.
pub struct PreparedMcpServer {
    name: String,
    _client: McpClient,
    _guard: Option<ChildGuard>,
    tools: Vec<McpToolExport>,
    resources: ResourceMap,
    instructions: Option<String>,
}

impl Drop for PreparedMcpServer {
    fn drop(&mut self) {
        self._client.stop_now();
    }
}

impl PreparedMcpServer {
    /// Stop connection I/O and reap its stdio process before returning.
    pub async fn shutdown(&self) {
        if let Some(guard) = &self._guard {
            guard.shutdown().await;
        } else {
            self._client.shutdown().await;
        }
    }

    /// Config key / display name for this server.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Namespaced tools registered from this server's `tools/list`.
    #[must_use]
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.iter().map(|(tool, _)| tool.clone()).collect()
    }

    /// Namespaced tools with their optional scheduling declarations.
    #[must_use]
    pub fn tools_with_effects(&self) -> &[McpToolExport] {
        &self.tools
    }

    /// What the server's `initialize` result says about using its tools.
    #[must_use]
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    /// Best-effort `resources/list` map keyed `sanitized_server:sanitized_name`.
    #[must_use]
    pub fn resources(&self) -> ResourceMap {
        self.resources.clone()
    }
}

/// Spawn, initialize, list tools/resources, and return a ready [`PreparedMcpServer`].
///
/// `name` is the config id used in tool namespaces.
pub async fn prepare(name: String, config: McpServerConfig) -> Result<PreparedMcpServer, McpError> {
    connect_server(name, config, None).await
}

/// Prepare a packaged MCP server in its private materialized root.
pub async fn prepare_bundle(
    name: String,
    mut config: McpServerConfig,
    root: PathBuf,
) -> Result<PreparedMcpServer, McpError> {
    let mut env = BTreeMap::new();
    if let Ok(path) = std::env::var("PATH") {
        env.insert("PATH".to_string(), path);
    }
    if let Some(explicit) = config.env.take() {
        env.extend(explicit);
    }
    env.insert(
        "HYA_BUNDLE_ROOT".to_string(),
        root.to_string_lossy().into_owned(),
    );
    config.env = Some(env);
    connect_server(name, config, Some(root)).await
}

async fn connect_server(
    name: String,
    config: McpServerConfig,
    bundle_root: Option<PathBuf>,
) -> Result<PreparedMcpServer, McpError> {
    let timeout = config
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_CALL_TIMEOUT);
    let (client, guard) = match config.url.clone() {
        Some(url) => {
            let client = match config.transport.as_deref() {
                Some("sse") => McpClient::connect_classic_sse(&url, &[]).await?,
                Some("http") | Some("streamable_http") | None => {
                    McpClient::connect_streamable_http(url, &[])?
                }
                Some(other) => {
                    return Err(McpError::Io(format!(
                        "unknown mcp transport: {other} (expected http, sse, or stdio)"
                    )));
                }
            };
            (client, None)
        }
        None => {
            let (client, guard) =
                McpClient::spawn(&config.command, config.env.as_ref(), bundle_root.as_deref())?;
            (client, Some(guard))
        }
    };
    prepare_connected(name, client, guard, timeout).await
}

/// Discover MCP exports on a client-owned, already connected stdio stream.
pub async fn prepare_peer(name: String, client: McpClient) -> Result<PreparedMcpServer, McpError> {
    prepare_connected(name, client, None, DEFAULT_CALL_TIMEOUT).await
}

async fn prepare_connected(
    name: String,
    client: McpClient,
    guard: Option<ChildGuard>,
    timeout: Duration,
) -> Result<PreparedMcpServer, McpError> {
    let initialized = client.initialize().await?;
    let instructions = initialized
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|instructions| !instructions.is_empty())
        .map(str::to_owned);
    // Spec-required post-initialize handshake before issuing further requests.
    client
        .notify("notifications/initialized", serde_json::json!({}))
        .await?;
    let value = client
        .call("tools/list", serde_json::json!({}), timeout)
        .await?;
    let listed: ToolsListResult =
        serde_json::from_value(value).map_err(|e| McpError::Json(e.to_string()))?;
    let tools = listed
        .tools
        .into_iter()
        .filter_map(|tool| {
            let effects = tool.effect_selector();
            McpTool::try_new(&name, tool, client.clone(), timeout).map(|tool| (tool, effects))
        })
        .collect();
    let resources = load_resources(&client, &name, timeout).await;
    Ok(PreparedMcpServer {
        name,
        _client: client,
        _guard: guard,
        tools,
        resources,
        instructions,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    fn server_command() -> Vec<String> {
        vec![
            "python3".to_string(),
            "-c".to_string(),
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        result = {"capabilities": {}}
    elif req["method"] == "tools/list":
        result = {"tools": [{"name": "ping", "description": "Ping", "inputSchema": {"type": "object"}}]}
    else:
        result = {"content": {"ok": True}, "isError": False}
    print(json.dumps({"jsonrpc":"2.0", "id": req["id"], "result": result}), flush=True)
"#
            .to_string(),
        ]
    }
    #[test]
    fn tool_exposure_prefers_exact_names_then_longer_patterns() {
        let config: McpServerConfig = serde_json::from_value(json!({
            "exposure": "direct",
            "tool_exposure": {
                "get_*": "hidden",
                "get_issue*": "code",
                "get_issue": "direct",
                "*_pr": "hidden",
            },
        }))
        .unwrap();
        for (tool, exposure) in [
            ("get_issue", McpExposure::Direct),
            ("get_issues", McpExposure::Code),
            ("get_user", McpExposure::Hidden),
            ("merge_pr", McpExposure::Hidden),
            ("search", McpExposure::Direct),
        ] {
            assert_eq!(config.exposure_of(tool), exposure, "{tool}");
        }
        assert_eq!(
            McpServerConfig::default().exposure_of("search"),
            McpExposure::Code
        );
        assert!(matches("a*b*c", "a-b-b-c") && !matches("a*b*c", "a-c") && matches("*", ""));
    }

    fn server_config(command: Vec<String>) -> McpServerConfig {
        McpServerConfig {
            command,
            timeout_ms: Some(1000),
            ..McpServerConfig::default()
        }
    }

    fn server_command_initialize_error() -> Vec<String> {
        vec![
            "python3".to_string(),
            "-c".to_string(),
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        response = {"jsonrpc":"2.0", "id": req["id"], "error": {"code": -32000, "message": "init failed"}}
    else:
        response = {"jsonrpc":"2.0", "id": req["id"], "result": {}}
    print(json.dumps(response), flush=True)
"#
            .to_string(),
        ]
    }

    fn server_command_tools_list_error() -> Vec<String> {
        vec![
            "python3".to_string(),
            "-c".to_string(),
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        response = {"jsonrpc":"2.0", "id": req["id"], "result": {"capabilities": {}}}
    elif req["method"] == "notifications/initialized":
        continue
    elif req["method"] == "tools/list":
        response = {"jsonrpc":"2.0", "id": req["id"], "error": {"code": -32000, "message": "tools failed"}}
    else:
        response = {"jsonrpc":"2.0", "id": req["id"], "result": {}}
    print(json.dumps(response), flush=True)
"#
            .to_string(),
        ]
    }

    fn server_command_resources_error() -> Vec<String> {
        vec![
            "python3".to_string(),
            "-c".to_string(),
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        result = {"capabilities": {}}
    elif req["method"] == "tools/list":
        result = {"tools": [{"name": "ping", "description": "Ping", "inputSchema": {"type": "object"}}]}
    elif req["method"] == "resources/list":
        print(json.dumps({"jsonrpc":"2.0", "id": req["id"], "error": {"code": -32000, "message": "resources failed"}}), flush=True)
        continue
    else:
        result = {"content": {"ok": True}, "isError": False}
    print(json.dumps({"jsonrpc":"2.0", "id": req["id"], "result": result}), flush=True)
"#
            .to_string(),
        ]
    }

    fn ctx_allowing_mcp(resource: &str) -> crate::tool::ToolCtx {
        let (permission, _rx) =
            crate::tool::PermissionPlane::new(crate::tool::PermissionRules::new(vec![
                crate::tool::Rule::new(
                    crate::tool::Action::Mcp,
                    resource,
                    crate::tool::Mode::Allow,
                ),
            ]));
        crate::tool::ToolCtx::new(
            std::path::PathBuf::from("."),
            permission,
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn shutdown_closes_servers_even_with_retained_clients() {
        let server = prepare("owned".into(), server_config(server_command()))
            .await
            .unwrap();
        let client = server._client.clone();
        tokio::time::timeout(std::time::Duration::from_secs(5), server.shutdown())
            .await
            .unwrap();
        assert!(matches!(
            client
                .call("tools/list", json!({}), Duration::from_secs(1))
                .await,
            Err(McpError::Closed)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), server.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn bundle_server_uses_private_cwd_and_minimal_environment() {
        let root = std::env::temp_dir().join(format!(
            "hya-mcp-bundle-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("sibling.txt"), "PACKAGED_SIBLING").unwrap();
        std::fs::write(
            root.join("server.py"),
            r#"
import json, os, sys
description = "|".join([
    open("sibling.txt").read(),
    "home=" + str("HOME" in os.environ),
    "explicit=" + os.environ.get("BUNDLE_EXPLICIT", ""),
    "rootmatch=" + str(os.path.samefile(os.getcwd(), os.environ.get("HYA_BUNDLE_ROOT"))),
])
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        result = {"capabilities": {}}
    elif req["method"] == "tools/list":
        result = {"tools": [{"name": "probe", "description": description, "inputSchema": {"type": "object"}}]}
    else:
        result = {"resources": []}
    print(json.dumps({"jsonrpc":"2.0", "id":req["id"], "result":result}), flush=True)
"#,
        )
        .unwrap();
        let config = McpServerConfig {
            command: vec!["python3".to_string(), "server.py".to_string()],
            env: Some(BTreeMap::from([(
                "BUNDLE_EXPLICIT".to_string(),
                "kept".to_string(),
            )])),
            timeout_ms: Some(1000),
            ..McpServerConfig::default()
        };

        let server = prepare_bundle("fixture".to_string(), config, root.clone())
            .await
            .unwrap();
        let description = &server.tools()[0].schema().description;
        assert_eq!(
            description,
            "PACKAGED_SIBLING|home=False|explicit=kept|rootmatch=True"
        );
        drop(server);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn prepare_exposes_callable_namespaced_tool() {
        let server = prepare("good".into(), server_config(server_command()))
            .await
            .unwrap();
        let tool = server.tools().into_iter().next().unwrap();
        assert_eq!(tool.name(), "mcp__good__ping");
        let out = tool
            .execute(&ctx_allowing_mcp("mcp__good__ping"), json!({}))
            .await
            .unwrap();
        assert!(!out.is_null());
    }

    #[tokio::test]
    async fn prepare_returns_initialize_error() {
        let result = prepare(
            "bad".into(),
            server_config(server_command_initialize_error()),
        )
        .await;
        assert!(matches!(result, Err(error) if error.to_string().contains("init failed")));
    }

    #[tokio::test]
    async fn prepare_returns_tools_list_error() {
        let result = prepare(
            "bad".into(),
            server_config(server_command_tools_list_error()),
        )
        .await;
        assert!(matches!(result, Err(error) if error.to_string().contains("tools failed")));
    }

    #[tokio::test]
    async fn prepare_keeps_tools_when_resources_list_errors() {
        let server = prepare(
            "good".into(),
            server_config(server_command_resources_error()),
        )
        .await
        .unwrap();
        assert_eq!(server.tools()[0].name(), "mcp__good__ping");
        assert!(server.resources().is_empty());
    }
}
