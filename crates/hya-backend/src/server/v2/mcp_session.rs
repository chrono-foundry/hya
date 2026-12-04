//! Connection-owned MCP exports for local editor sessions: stdio servers the
//! editor adapter bridges over private sockets, and remote HTTP/SSE servers.
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::engine::{RuntimeSource, RuntimeSourceExport, RuntimeSourceId, RuntimeSourceKind};
use axum::{
    Router,
    extract::State,
    http::{Extensions, HeaderMap},
    response::sse::{Event, KeepAlive, Sse},
    routing::post,
};
use futures::{Stream, StreamExt, stream};
use hya_api::v2 as pb;
use tokio::net::UnixStream;

use super::{Json, V2Error};
use crate::server::ServerState;

pub(super) fn router() -> Router<ServerState> {
    Router::new().route("/v2/mcp/session", post(http_open))
}

async fn http_open(
    State(state): State<ServerState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(request): Json<pb::OpenMcpSessionRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, V2Error> {
    super::relay::require_local_owner(&extensions, &headers)?;
    Ok(Sse::new(open(state, request).await?.map(|frame| {
        Ok(Event::default().data(serde_json::json!({"session":frame.session}).to_string()))
    }))
    .keep_alive(KeepAlive::default()))
}

/// The newest lease of each session holding client peers. A stream that
/// attaches to a session replaces its peers, and the replaced stream's later
/// close must not remove them.
static LEASES: LazyLock<Mutex<HashMap<hya_native_v3_wire::domain::SessionId, u64>>> =
    LazyLock::new(Default::default);
static NEXT_LEASE: AtomicU64 = AtomicU64::new(0);

struct Lease {
    engine: Arc<crate::engine::SessionEngine>,
    id: hya_native_v3_wire::domain::SessionId,
    generation: u64,
    // Dropping the prepared peers closes even the clients held by in-flight tools.
    _peers: Vec<hya_plugin::mcp::PreparedMcpServer>,
}
impl Lease {
    fn install(
        engine: Arc<crate::engine::SessionEngine>,
        id: hya_native_v3_wire::domain::SessionId,
        sources: Vec<RuntimeSource>,
        peers: Vec<hya_plugin::mcp::PreparedMcpServer>,
    ) -> Self {
        let generation = NEXT_LEASE.fetch_add(1, Ordering::Relaxed);
        let mut leases = LEASES.lock().unwrap_or_else(PoisonError::into_inner);
        engine.set_session_mcp_sources(id, sources);
        leases.insert(id, generation);
        Self {
            engine,
            id,
            generation,
            _peers: peers,
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut leases = LEASES.lock().unwrap_or_else(PoisonError::into_inner);
        if leases.get(&self.id) == Some(&self.generation) {
            leases.remove(&self.id);
            self.engine.set_session_mcp_sources(self.id, Vec::new());
        }
    }
}

fn invalid() -> V2Error {
    V2Error::invalid_argument("expected a private hya ACP socket owned by the daemon user")
}

async fn peer_socket(path: &Path) -> Result<UnixStream, V2Error> {
    // Only the reserved /tmp/hya-acp-*/peer-* namespace is a dial target.
    // Reject relative components, links and paths through other directories.
    let dir = path.parent().ok_or_else(invalid)?;
    if dir.parent() != Some(Path::new("/tmp"))
        || !dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("hya-acp-"))
        || !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("peer-"))
    {
        return Err(invalid());
    }
    // SAFETY: geteuid takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let directory = tokio::fs::symlink_metadata(dir)
        .await
        .map_err(|_| invalid())?;
    let socket = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| invalid())?;
    if !directory.is_dir()
        || directory.mode() & 0o077 != 0
        || directory.uid() != uid
        || !socket.file_type().is_socket()
        || socket.uid() != uid
    {
        return Err(invalid());
    }
    let stream = UnixStream::connect(path).await.map_err(|_| invalid())?;
    if stream.peer_cred().map_err(|_| invalid())?.uid() != uid {
        return Err(invalid());
    }
    Ok(stream)
}

/// Connect one client-supplied peer: a bridged stdio socket or a remote URL.
async fn connect_peer(peer: &pb::SessionMcpPeer) -> Result<hya_plugin::mcp::McpClient, V2Error> {
    if peer.url.is_empty() {
        let (reader, writer) = peer_socket(Path::new(&peer.socket)).await?.into_split();
        return Ok(hya_plugin::mcp::McpClient::new(reader, writer));
    }
    if !peer.socket.is_empty()
        || !(peer.url.starts_with("http://") || peer.url.starts_with("https://"))
    {
        return Err(V2Error::invalid_argument(format!(
            "MCP server `{}` needs either a socket or an http(s) url",
            peer.name
        )));
    }
    let headers: Vec<_> = peer
        .headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    let connected = match peer.transport.as_str() {
        "" | "http" => {
            hya_plugin::mcp::McpClient::connect_streamable_http(peer.url.clone(), &headers)
        }
        "sse" => hya_plugin::mcp::McpClient::connect_classic_sse(&peer.url, &headers).await,
        other => {
            return Err(V2Error::invalid_argument(format!(
                "unknown MCP transport `{other}` (expected http or sse)"
            )));
        }
    };
    connected
        .map_err(|error| V2Error::invalid_argument(format!("MCP server `{}`: {error}", peer.name)))
}

pub(super) async fn open(
    state: ServerState,
    request: pb::OpenMcpSessionRequest,
) -> Result<impl Stream<Item = pb::OpenMcpSessionResponse> + Send + use<>, V2Error> {
    if request.session.is_empty() && request.peers.is_empty() {
        return Err(V2Error::invalid_argument("MCP peers required"));
    }
    if request.session.is_empty()
        && (!Path::new(&request.workdir).is_absolute()
            || !tokio::fs::metadata(&request.workdir)
                .await
                .is_ok_and(|m| m.is_dir()))
    {
        return Err(V2Error::invalid_argument(
            "absolute workdir or an existing session required",
        ));
    }
    let mut names = HashSet::new();
    let mut peers = Vec::new();
    let mut sources = Vec::new();
    for peer in request.peers {
        if !hya_plugin::mcp::bridge::valid_server_name(&peer.name)
            || !names.insert(peer.name.clone())
        {
            return Err(V2Error::invalid_argument(
                "MCP names must be distinct namespace segments (letters, digits, hyphens or underscores, without double underscores)",
            ));
        }
        let prepared =
            hya_plugin::mcp::manager::prepare_peer(peer.name.clone(), connect_peer(&peer).await?)
                .await
                .map_err(|error| {
                    V2Error::invalid_argument(format!(
                        "MCP server `{}` discovery failed: {error}",
                        peer.name
                    ))
                })?;
        let exports = prepared
            .tools()
            .into_iter()
            .map(|tool| {
                let name = tool.name().to_owned();
                RuntimeSourceExport::tool(
                    &name,
                    &name,
                    Vec::new(),
                    tool,
                    hya_tool::ToolPermission::Mcp,
                )
            })
            .collect();
        sources.push(
            RuntimeSource::new(
                RuntimeSourceId::new(RuntimeSourceKind::Mcp, peer.name),
                [0; 32],
                Arc::new(()),
                exports,
            )
            .with_resources(prepared.resources()),
        );
        peers.push(prepared);
    }
    let session = if request.session.is_empty() {
        let Json(created) = super::session::create_session(
            State(state.clone()),
            Json(pb::CreateSessionRequest {
                workdir: Some(request.workdir),
                model: request.model,
                ephemeral: request.ephemeral,
                temp_chat: request.temp_chat,
                ..Default::default()
            }),
        )
        .await?;
        created
            .session
            .ok_or_else(|| V2Error::invalid_argument("missing created session"))?
            .id
    } else {
        let id = super::session::parse_session(&request.session)?;
        if state
            .engine
            .read_projection_shared(id)
            .await?
            .session
            .id
            .is_none()
        {
            return Err(V2Error::session_not_found(&request.session));
        }
        request.session
    };
    let id = super::session::parse_session(&session)?;
    let lease = Lease::install(state.engine.clone(), id, sources, peers);
    let closed = state.streams.closed();
    Ok(
        stream::once(async move { pb::OpenMcpSessionResponse { session } }).chain(
            stream::once(async move {
                closed.await;
                drop(lease);
                None
            })
            .filter_map(futures::future::ready),
        ),
    )
}
