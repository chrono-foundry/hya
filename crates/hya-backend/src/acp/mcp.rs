//! Run editor-provided commands in the adapter, with the editor session cwd.
//! Only connected MCP byte streams cross into the shared backend; the backend
//! connects to editor-provided HTTP and SSE servers itself.
use std::{os::unix::fs::PermissionsExt, path::Path, process::Stdio};

use agent_client_protocol::v1::schema as acp;
use anyhow::{Context, ensure};
use hya_api::v2 as pb;
use tokio::{net::UnixListener, process::Command};
use tokio_util::sync::{CancellationToken, DropGuard};

pub(super) struct Peers {
    /// Dropping it stops every bridge, which then kills and reaps its server.
    /// Aborting the bridges instead would leave each killed server a zombie
    /// until tokio's best-effort background reaping gets to it.
    _stop: DropGuard,
    pub(super) disconnected: CancellationToken,
}

impl Peers {
    /// Connect `servers` to `session`, or to a new session in `cwd` (a temp
    /// chat with `temp_chat`).
    pub(super) async fn open(
        url: &str,
        cwd: &Path,
        model: String,
        servers: Vec<acp::McpServer>,
        session: Option<&str>,
        temp_chat: bool,
    ) -> anyhow::Result<(String, Self)> {
        let mut dir = None;
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let mut peers = Vec::new();
        for server in servers {
            let (name, transport, url, headers) = match server {
                acp::McpServer::Stdio(server) => {
                    let dir = match &dir {
                        Some(dir) => dir,
                        None => dir.insert(
                            tempfile::Builder::new()
                                .prefix("hya-acp-")
                                .permissions(std::fs::Permissions::from_mode(0o700))
                                .tempdir_in("/tmp")?,
                        ),
                    };
                    peers.push(bridged(dir, server, cwd, &stop)?);
                    continue;
                }
                acp::McpServer::Http(server) => (server.name, "http", server.url, server.headers),
                acp::McpServer::Sse(server) => (server.name, "sse", server.url, server.headers),
                _ => anyhow::bail!("unsupported MCP server transport"),
            };
            peers.push(pb::SessionMcpPeer {
                name,
                url,
                transport: transport.to_owned(),
                headers: headers
                    .into_iter()
                    .map(|header| pb::McpHeader {
                        name: header.name,
                        value: header.value,
                    })
                    .collect(),
                ..Default::default()
            });
        }
        let transport = tonic::transport::Endpoint::from_shared(url.to_owned())?
            .connect()
            .await?;
        let mut grpc = tonic::client::Grpc::new(transport);
        grpc.ready()
            .await
            .map_err(|error| tonic::Status::unknown(format!("Service was not ready: {error}")))?;
        let request = pb::OpenMcpSessionRequest {
            workdir: cwd.to_string_lossy().into_owned(),
            model,
            peers,
            session: session.unwrap_or_default().to_owned(),
            ephemeral: session.is_none(),
            temp_chat,
        };
        let mut lease: tonic::Streaming<pb::OpenMcpSessionResponse> = grpc
            .server_streaming(
                tonic::Request::new(request),
                tonic::codegen::http::uri::PathAndQuery::from_static("/hya.v2.Mcp/OpenMcpSession"),
                tonic::codec::ProstCodec::default(),
            )
            .await?
            .into_inner();
        let id = lease
            .message()
            .await?
            .context("MCP lease ended before the session was ready")?
            .session;
        let disconnected = CancellationToken::new();
        let closed = disconnected.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = lease.message() => closed.cancel(),
                () = stop.cancelled() => {}
            }
        });
        Ok((
            id,
            Self {
                _stop: guard,
                disconnected,
            },
        ))
    }
}

/// Listen for the backend on a private socket that runs `server` once it connects.
fn bridged(
    dir: &tempfile::TempDir,
    server: acp::McpServerStdio,
    cwd: &Path,
    stop: &CancellationToken,
) -> anyhow::Result<pb::SessionMcpPeer> {
    ensure!(
        server.command.is_absolute(),
        "MCP command must be an absolute path"
    );
    let socket = dir.path().join(format!(
        "peer-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    let listener = UnixListener::bind(&socket)?;
    let peer = pb::SessionMcpPeer {
        name: server.name.clone(),
        socket: socket.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let cwd = cwd.to_path_buf();
    let stop = stop.clone();
    tokio::spawn(async move {
        let name = server.name.clone();
        // The backend cannot see spawn errors; stderr is the editor's agent log.
        if let Err(error) = bridge(listener, server, cwd, stop).await {
            eprintln!("hya acp: MCP server `{name}`: {error:#}");
        }
    });
    Ok(peer)
}

/// Accept the backend's connection, then run the server and pipe its stdio.
async fn bridge(
    listener: UnixListener,
    server: acp::McpServerStdio,
    cwd: std::path::PathBuf,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let (stream, _) = tokio::select! {
        accepted = listener.accept() => accepted?,
        () = stop.cancelled() => return Ok(()),
    };
    // SAFETY: geteuid takes no arguments and cannot fail.
    ensure!(
        stream.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "unexpected MCP peer"
    );
    let command = server.command;
    let mut child = Command::new(&command)
        .args(server.args)
        .envs(server.env.into_iter().map(|v| (v.name, v.value)))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {}", command.display()))?;
    let (mut read, mut write) = stream.into_split();
    let mut input = child.stdin.take().context("missing MCP input")?;
    let mut output = child.stdout.take().context("missing MCP output")?;
    tokio::select! {
        r = tokio::io::copy(&mut read, &mut input) => { r?; },
        r = tokio::io::copy(&mut output, &mut write) => { r?; },
        r = child.wait() => {
            let status = r?;
            ensure!(status.success(), "exited with {status}");
            return Ok(());
        }
        () = stop.cancelled() => {}
    }
    child.kill().await?;
    Ok(())
}
