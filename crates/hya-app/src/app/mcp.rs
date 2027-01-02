//! Managed MCP servers and session-local sources. Only a trusted owner may
//! supply peer addresses. The transport authorizes requests before admission.
use super::{
    control::{ApiError, McpControl, parse_session},
    sessions::{SessionDefaults, Sessions},
};
use crate::{
    engine::{
        RuntimeSource, RuntimeSourceExport, RuntimeSourceId, RuntimeSourceKind,
        runtime_registry::SessionSourceLease,
    },
    plugin::mcp::{
        McpClient, McpError, McpServerConfig, McpStatus, PreparedMcpServer, manager,
        valid_server_name,
    },
    tool::ToolPermission,
};
use hya_api::error::Code;
use hya_api::v2 as pb;
use hya_domain::domain::SessionId;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::{collections::HashSet, path::Path, sync::Arc};
#[cfg(unix)]
use tokio::net::UnixStream;

fn mcp_server_pb(
    name: &str,
    status: &McpStatus,
    tools: Option<&Vec<String>>,
) -> pb::McpServerStatus {
    use pb::McpServerState as S;
    let (state, error, auth_required) = match status {
        McpStatus::Connecting => (S::Desired, String::new(), false),
        McpStatus::Connected => (S::Connected, String::new(), false),
        McpStatus::Disabled => (S::Disconnected, String::new(), false),
        McpStatus::Failed { error } => (S::Failed, error.clone(), false),
        McpStatus::NeedsAuth => (S::Desired, String::new(), true),
        McpStatus::NeedsClientRegistration { error } => (S::Failed, error.clone(), true),
    };
    let tools = if matches!(status, McpStatus::Connected) {
        tools.cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    pb::McpServerStatus {
        name: name.into(),
        state: state as i32,
        error,
        auth_required,
        tools,
    }
}
pub struct McpServers<'a>(pub &'a dyn McpControl);
impl McpServers<'_> {
    async fn one(&self, name: &str) -> pb::McpServerStatus {
        let (s, t) = (self.0.status().await, self.0.tools().await);
        mcp_server_pb(
            name,
            s.get(name).unwrap_or(&McpStatus::Disabled),
            t.get(name),
        )
    }

    pub async fn status(&self) -> pb::GetMcpStatusResponse {
        let (s, t) = (self.0.status().await, self.0.tools().await);
        pb::GetMcpStatusResponse {
            servers: s
                .iter()
                .map(|(n, st)| mcp_server_pb(n, st, t.get(n)))
                .collect(),
        }
    }
    pub async fn add(&self, req: pb::AddMcpServerRequest) -> Result<pb::McpServerStatus, ApiError> {
        let cfg = match req.transport {
            Some(pb::add_mcp_server_request::Transport::Command(c)) => McpServerConfig {
                command: std::iter::once(c.command).chain(c.args).collect(),
                env: (!c.env.is_empty()).then(|| c.env.into_iter().collect()),
                enabled: req.enabled,
                ..McpServerConfig::default()
            },
            Some(pb::add_mcp_server_request::Transport::Url(u)) => McpServerConfig {
                url: Some(u.url),
                enabled: req.enabled,
                ..McpServerConfig::default()
            },
            None => return Err(ApiError::invalid_argument("missing mcp transport")),
        };
        self.0.upsert(req.name.clone(), cfg).await.map_err(|e| {
            if e.starts_with("duplicate tool name") {
                ApiError::unavailable(e)
            } else {
                ApiError::internal(e)
            }
        })?;
        Ok(self.one(&req.name).await)
    }
    pub async fn set_enabled(
        &self,
        name: String,
        enable: bool,
    ) -> Result<pb::McpServerStatus, ApiError> {
        if !self
            .0
            .set_enabled(name.clone(), enable)
            .await
            .map_err(ApiError::unavailable)?
        {
            return Err(ApiError::not_found(format!("unknown mcp server: {name}")));
        }
        Ok(self.one(&name).await)
    }
}
#[cfg(unix)]
async fn connect_mcp_socket_peer(peer: &pb::SessionMcpPeer) -> Result<McpClient, ApiError> {
    let bad =
        || ApiError::invalid_argument("expected a private hya ACP socket owned by the daemon user");
    let p = Path::new(&peer.socket);
    let dir = p.parent().ok_or_else(bad)?;
    let starts = |path: &Path, pfx| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(pfx))
    };
    let temp_dir = std::env::temp_dir();
    if dir.parent() != Some(temp_dir.as_path()) || !starts(dir, "hya-acp-") || !starts(p, "peer-") {
        return Err(bad());
    }
    // SAFETY: geteuid takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let (dm, sm) = (
        tokio::fs::symlink_metadata(dir).await.map_err(|_| bad())?,
        tokio::fs::symlink_metadata(p).await.map_err(|_| bad())?,
    );
    if !dm.is_dir()
        || dm.mode() & 0o077 != 0
        || dm.uid() != uid
        || !sm.file_type().is_socket()
        || sm.uid() != uid
    {
        return Err(bad());
    }
    let stream = UnixStream::connect(p).await.map_err(|_| bad())?;
    if stream.peer_cred().map_err(|_| bad())?.uid() != uid {
        return Err(bad());
    }
    let (r, w) = stream.into_split();
    Ok(McpClient::new(r, w))
}

/// No socket-peer transport off Unix (e.g. Windows): reject socket peers
/// with the same error as other unsupported peers.
#[cfg(not(unix))]
async fn connect_mcp_socket_peer(_peer: &pb::SessionMcpPeer) -> Result<McpClient, ApiError> {
    Err(ApiError::invalid_argument(
        "expected a private hya ACP socket owned by the daemon user",
    ))
}

async fn connect_mcp_peer(peer: &pb::SessionMcpPeer) -> Result<McpClient, ApiError> {
    if peer.url.is_empty() {
        return connect_mcp_socket_peer(peer).await;
    }
    if !peer.socket.is_empty()
        || !(peer.url.starts_with("http://") || peer.url.starts_with("https://"))
    {
        return Err(ApiError::invalid_argument(format!(
            "MCP server `{}` needs either a socket or an http(s) url",
            peer.name
        )));
    }
    let hdrs: Vec<_> = peer
        .headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    let invalid = |e| ApiError::invalid_argument(format!("MCP server `{}`: {e}", peer.name));
    match peer.transport.as_str() {
        "" | "http" => McpClient::connect_streamable_http(peer.url.clone(), &hdrs).map_err(invalid),
        "sse" => {
            // A streamable client checks the url and headers without connecting,
            // so a failed SSE connect below is a startup failure, not bad input.
            McpClient::connect_streamable_http(peer.url.clone(), &hdrs).map_err(invalid)?;
            McpClient::connect_classic_sse(&peer.url, &hdrs)
                .await
                .map_err(|e| mcp_startup_failed(&peer.name, "connect", &e))
        }
        other => Err(ApiError::invalid_argument(format!(
            "unknown MCP transport `{other}`"
        ))),
    }
}

/// A valid MCP peer that could not start. Clients may show only this message,
/// so it names the server and the failing phase. It never includes the url or
/// header values, which can carry credentials.
fn mcp_startup_failed(name: &str, phase: &str, e: &dyn std::fmt::Display) -> ApiError {
    ApiError::unavailable(format!("MCP server `{name}` failed during {phase}: {e}"))
}

/// Failures that leave the session usable without the peer: it is rate limited,
/// or it is reachable but the user has not signed in to it yet (401/403).
fn can_continue_without_peer(error: &manager::McpStartupError) -> bool {
    match &error.error {
        McpError::Rpc { code, .. } => *code == -32010,
        McpError::Http { status, .. } => matches!(status, 401 | 403 | 429),
        _ => false,
    }
}

/// Keeping this value live owns the registered peer connections. Dropping
/// it unregisters only this lease, even when the session is shared.
#[must_use = "dropping the lease closes the session's MCP peers"]
pub struct McpSession {
    pub session: SessionId,
    _lease: SessionSourceLease,
    _peers: Vec<PreparedMcpServer>,
}

/// Prepare all peers before creating a session or changing its registry.
/// The caller must have authorized the local owner, as for other host controls.
pub async fn open_session(
    sessions: &Sessions<'_>,
    defaults: &SessionDefaults<'_>,
    req: pb::OpenMcpSessionRequest,
    schedule: impl FnOnce(SessionId),
) -> Result<McpSession, ApiError> {
    if req.session.is_empty() && req.peers.is_empty() {
        return Err(ApiError::invalid_argument("MCP peers required"));
    }
    if req.session.is_empty()
        && (!Path::new(&req.workdir).is_absolute()
            || !tokio::fs::metadata(&req.workdir)
                .await
                .is_ok_and(|m| m.is_dir()))
    {
        return Err(ApiError::invalid_argument(
            "absolute workdir or an existing session required",
        ));
    }
    let (mut names, mut peers, mut sources) = (HashSet::new(), Vec::new(), Vec::new());
    for peer in req.peers {
        if !valid_server_name(&peer.name) || !names.insert(peer.name.clone()) {
            return Err(ApiError::invalid_argument(
                "MCP names must be distinct namespace segments",
            ));
        }
        let client = match connect_mcp_peer(&peer).await {
            Ok(client) => client,
            Err(error) if error.code() == Code::Unavailable => {
                eprintln!("hya: {}; continuing without it", error.message);
                continue;
            }
            Err(error) => return Err(error),
        };
        let prep = match manager::prepare_peer(peer.name.clone(), client).await {
            Ok(prep) => prep,
            Err(error) if can_continue_without_peer(&error) => {
                eprintln!(
                    "hya: MCP server `{}` failed during {error}; continuing without it",
                    peer.name
                );
                continue;
            }
            Err(error) => return Err(mcp_startup_failed(&peer.name, error.phase, &error.error)),
        };
        let exports = prep
            .tools_with_effects()
            .iter()
            .map(|(tool, effects)| {
                let name = tool.name();
                RuntimeSourceExport::tool(name, name, Vec::new(), tool.clone(), ToolPermission::Mcp)
                    .with_effect_selector(effects.clone())
            })
            .collect();
        sources.push(
            RuntimeSource::new(
                RuntimeSourceId::new(RuntimeSourceKind::Mcp, peer.name),
                [0; 32],
                Arc::new(()),
                exports,
            )
            .with_resources(prep.resources()),
        );
        peers.push(prep);
    }
    let session = if req.session.is_empty() {
        let creq = pb::CreateSessionRequest {
            workdir: Some(req.workdir),
            model: req.model,
            ephemeral: req.ephemeral,
            temp_chat: req.temp_chat,
            ..Default::default()
        };
        sessions.create(creq, defaults, schedule).await?
    } else {
        let id = parse_session(&req.session)?;
        sessions.require(id).await?;
        id
    };
    Ok(McpSession {
        session,
        _lease: sessions.engine.lease_session_mcp_sources(session, sources),
        _peers: peers,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, sync::Arc};

    #[test]
    fn only_rate_limit_and_auth_startup_failures_are_degraded() {
        let rate_limited = manager::McpStartupError {
            phase: "tools/list",
            error: McpError::Rpc {
                code: -32010,
                message: "Rate limit exceeded".into(),
            },
        };
        let malformed = manager::McpStartupError {
            phase: "tools/list",
            error: McpError::Json("invalid page".into()),
        };
        let http_rate_limited = manager::McpStartupError {
            phase: "tools/list",
            error: McpError::Http {
                status: 429,
                detail: "too many requests".into(),
            },
        };

        assert!(can_continue_without_peer(&rate_limited));
        assert!(can_continue_without_peer(&http_rate_limited));
        for (status, degraded) in [(401, true), (403, true), (404, false), (500, false)] {
            let failed = manager::McpStartupError {
                phase: "initialize",
                error: McpError::Http {
                    status,
                    detail: String::new(),
                },
            };
            assert_eq!(can_continue_without_peer(&failed), degraded, "{status}");
        }
        assert!(!can_continue_without_peer(&malformed));
    }

    #[tokio::test]
    async fn remote_headers_resolve_references_and_reach_the_server() {
        use crate::app::runtime_reconcile::{RuntimeMcpControl, RuntimeReconciler};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Answer every connection with 401 until one carries the
            // Authorization header: a client may probe with a headerless
            // request (or retry) before the credentialed one.
            let mut captured = String::new();
            for _ in 0..8 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    if socket.read_buf(&mut head).await.unwrap() == 0 {
                        break;
                    }
                }
                // Drain the request body before responding: closing with
                // unread bytes makes Windows reset the connection (10054)
                // and the client never sees the 401.
                let text0 = String::from_utf8_lossy(&head).into_owned();
                let len0 = text0
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let split = text0.find("\r\n\r\n").map_or(text0.len(), |i| i + 4);
                let mut have = text0.len() - split;
                let mut buf = [0u8; 4096];
                while have < len0 {
                    match socket.read(&mut buf).await.unwrap() {
                        0 => break,
                        n => have += n,
                    }
                }
                socket
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                let text = String::from_utf8_lossy(&head).into_owned();
                if text.to_ascii_lowercase().contains("authorization:") {
                    captured = text;
                    break;
                }
                if captured.is_empty() {
                    captured = text;
                }
            }
            captured
        });
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "s3cret\n").unwrap();
        let remote = |authorization: String| McpServerConfig {
            url: Some(url.clone()),
            headers: Some(BTreeMap::from([("Authorization".into(), authorization)])),
            ..McpServerConfig::default()
        };
        let runtime = Arc::new(crate::engine::RuntimeRegistry::new(
            Default::default(),
            crate::app::builtin_agent_catalog().unwrap(),
        ));
        let control = RuntimeMcpControl::new(Arc::new(RuntimeReconciler::new(
            runtime,
            crate::app::config::resolve_mcp_secrets,
        )));
        let connect = async |spec| {
            let _ = control.upsert("remote".into(), spec).await;
            match control.status().await.remove("remote") {
                Some(McpStatus::Failed { error }) => error,
                status => panic!("the server refuses every request: {status:?}"),
            }
        };

        let error = connect(remote("Bearer {env:HYA_TEST_UNSET_REFERENCE}".into())).await;
        assert!(
            error.starts_with("MCP_HEADERS_FAILED") && error.contains("HYA_TEST_UNSET_REFERENCE"),
            "{error}"
        );
        let error = connect(remote(format!("Bearer {{file:{}}}", token.display()))).await;
        assert!(
            error.contains("401") && !error.contains("s3cret"),
            "{error}"
        );
        let head = server.await.unwrap();
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer s3cret\r\n"),
            "{head}"
        );
    }
}
