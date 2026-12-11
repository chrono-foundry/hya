//! ACP v1 stdio frontend to the local database's backend.
use crate::daemon;
use crate::server::{QuestionInfo, QuestionOption};
use agent_client_protocol::{
    Client, ConnectTo, Error, Result, Stdio,
    schema::ProtocolVersion,
    v1::{ConnectionTo, Responder, schema as acp},
};
use base64::Engine as _;
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{BoxStream, FuturesUnordered},
};
use hya_api::{
    sdk::{Sdk, SdkError, SessionMirror},
    v2 as pb,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio as ProcStdio,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{net::UnixListener, process::Command, sync::Notify};
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};

use acp::*;
use pb::{
    ApprovalScope as ASc, AuthStatus, FinishReason, InteractionType,
    PermissionGroupDecision as PGD, Role, TodoStatus, ToolExecutionState as TES, TurnState,
    respond_interaction_request::Response as R, stream_event::Payload as P,
};

type Editor = ConnectionTo<Client>;
type Live<'a> = BoxStream<'a, std::result::Result<pb::StreamFrame, SdkError>>;
type SdkRes<T> = std::result::Result<T, SdkError>;
const BUSY_MS: [u64; 10] = [100, 150, 250, 400, 600, 800, 1000, 1000, 1000, 1000];
const GROUP_ALLOW: [(&str, &str, ASc); 4] = [
    ("allow_step", "Allow for this step", ASc::Step),
    ("allow_turn", "Allow for this turn", ASc::Turn),
    ("allow_session", "Allow for this session", ASc::Session),
    ("allow_always", "Always allow", ASc::Always),
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn ne(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}
fn js<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a str> {
    v.and_then(|v| v[k].as_str())
}
fn inv(m: impl Into<String>) -> Error {
    Error::invalid_params().data(m.into())
}
/// A failed turn. A provider can fail without a cause, so the JSON-RPC
/// message falls back to a generic one rather than going out empty.
fn failed_turn(code: String, msg: String) -> Error {
    if code == "provider_auth" {
        let hint = "Configure the provider or run `hya auth login <provider>` in a terminal.";
        return Error::auth_required().data(json!({"code": code, "message": msg, "hint": hint}));
    }
    let msg = if msg.trim().is_empty() {
        "Turn failed without an error message".to_owned()
    } else {
        msg
    };
    Error::new(-32011, msg).data(json!({"code": code}))
}
/// `-32012`: a valid MCP server from `mcpServers` could not start. The daemon's
/// message names the server and the failing phase; malformed input stays `-32602`.
fn peers(e: &anyhow::Error) -> Error {
    match e.downcast_ref::<tonic::Status>() {
        Some(s) if s.code() == tonic::Code::Unavailable => {
            Error::new(-32012, s.message()).data(json!({"code": "mcp_startup_failed"}))
        }
        _ => inv(e.to_string()),
    }
}
fn unk(id: &str) -> Error {
    Error::new(-32002, "Unknown session").data(json!({"sessionId": id}))
}
fn miss(c: &str) -> bool {
    matches!(c, "session_not_found" | "invalid_argument")
}
fn api(e: SdkError) -> Error {
    match e {
        SdkError::Api { ref code, .. } if code == "session_busy" => {
            Error::new(-32010, "Session is busy")
        }
        SdkError::Api { code, message } if code == "invalid_argument" => inv(message),
        other => Error::into_internal_error(other),
    }
}
fn ok<T>(r: SdkRes<T>) -> Result<T> {
    r.map_err(api)
}
fn sok<T>(id: &str, r: SdkRes<T>) -> Result<T> {
    match r {
        Err(SdkError::Api { code, .. }) if miss(&code) => Err(unk(id)),
        other => ok(other),
    }
}
fn ev_of(f: pb::StreamFrame) -> Option<pb::StreamEvent> {
    match f.frame {
        Some(pb::stream_frame::Frame::Event(e)) => Some(e),
        _ => None,
    }
}
fn wants_of(c: &ClientCapabilities) -> u8 {
    let sc = c.session.as_ref();
    let e = u8::from(c.elicitation.as_ref().is_some_and(|x| x.form.is_some()));
    let co = u8::from(sc.is_some_and(|s| s.compaction.is_some()));
    let n = u8::from(sc.is_some_and(|s| s.notices.is_some()));
    e | (co << 1) | (n << 2)
}
async fn paginate<T, R, Fut: std::future::Future<Output = SdkRes<R>>>(
    mut f: impl FnMut(pb::PageRequest) -> Fut,
    mut ex: impl FnMut(R) -> (Vec<T>, Option<pb::PageInfo>),
) -> Result<Vec<T>> {
    let (mut out, mut cursor) = (Vec::new(), String::new());
    loop {
        let (items, info) = ex(ok(f(pb::PageRequest { cursor, limit: 500 }).await)?);
        out.extend(items);
        let Some(n) = info.filter(|n| n.has_more) else {
            return Ok(out);
        };
        cursor = n.next_cursor;
    }
}
async fn next_events(
    sdk: &Sdk,
    id: &str,
    since: u64,
) -> SdkRes<Option<(u64, Vec<pb::StreamEvent>)>> {
    let p = sdk.list_events(id, since).await?;
    Ok((p.next_seq > since).then_some((p.next_seq, p.events)))
}

#[derive(Default)]
struct Config(
    Vec<pb::PermissionModeSummary>,
    Vec<pb::ModelSummary>,
    String,
    String,
    String,
);
impl Config {
    async fn read(sdk: &Sdk, s: &pb::SessionInfo) -> Result<Self> {
        let modes = ok(sdk.list_session_permission_modes(&s.id).await)?.modes;
        let mut models = paginate(
            |p| async move { sdk.list_models(&p).await },
            |r| (r.models, r.page),
        )
        .await?;
        let ok_a = |a| {
            matches!(
                AuthStatus::try_from(a),
                Ok(AuthStatus::Credentialed | AuthStatus::NotApplicable)
            )
        };
        models.retain(|m| ok_a(m.auth));
        let mut c = Self(modes, models, String::new(), String::new(), String::new());
        c.follow(s);
        Ok(c)
    }
    fn follow(&mut self, s: &pb::SessionInfo) {
        self.2.clone_from(&s.permission_mode);
        if let Some(m) = &s.model {
            self.3 = format!("{}/{}", m.provider_id, m.model_id);
            self.4.clone_from(&m.variant);
        }
    }
    fn cur(&self) -> Option<&pb::ModelSummary> {
        self.1.iter().find(|m| m.id == self.3)
    }
    fn views(&self) -> (SessionModeState, Vec<SessionConfigOption>) {
        use SessionConfigOption as O;
        use SessionConfigOptionCategory as C;
        use SessionConfigSelectOption as S;
        let (mut ms, mut sm, mut md) = (Vec::new(), Vec::new(), Vec::new());
        for m in &self.0 {
            let d = ne(&m.description);
            ms.push(SessionMode::new(m.id.clone(), m.title.clone()).description(d.clone()));
            sm.push(S::new(m.id.clone(), m.title.clone()).description(d));
        }
        if self.cur().is_none() && !self.3.is_empty() {
            md.push(S::new(self.3.clone(), self.3.clone()));
        }
        for m in &self.1 {
            let n = if m.display_name.is_empty() {
                &m.id
            } else {
                &m.display_name
            };
            md.push(S::new(m.id.clone(), n.clone()).description(m.id.clone()));
        }
        let mut opts = vec![
            O::select("mode", "Mode", self.2.clone(), sm).category(C::Mode),
            O::select("model", "Model", self.3.clone(), md).category(C::Model),
        ];
        let eff = self.cur().map_or(&[][..], |m| &m.reasoning_variants);
        if !eff.is_empty() {
            let mut ch = vec![S::new("default", "default")];
            for e in eff {
                ch.push(S::new(e.clone(), e.clone()));
            }
            let cur = ne(&self.4).unwrap_or_else(|| "default".into());
            opts.push(O::select("effort", "Thinking effort", cur, ch).category(C::ThoughtLevel));
        }
        (SessionModeState::new(self.2.clone(), ms), opts)
    }
    fn update(
        &self,
        sid: &str,
        id: &str,
        val: &SessionConfigOptionValue,
    ) -> Result<pb::UpdateSessionRequest> {
        let u = || inv(format!("unknown value for `{id}`"));
        let v = val.as_value_id().ok_or_else(u)?.0.as_ref();
        let mut req = pb::UpdateSessionRequest {
            session: sid.into(),
            ..Default::default()
        };
        let mr = |m: &str, e: &str| ne(e).map_or_else(|| m.into(), |e| format!("{m}#{e}"));
        let eff = self.cur().map_or(&[][..], |m| &m.reasoning_variants);
        match id {
            "mode" if self.0.iter().any(|m| m.id == v) => req.permission_mode = Some(v.into()),
            "model" if v == self.3 => req.model = Some(mr(v, &self.4)),
            "model" => {
                let m = self.1.iter().find(|m| m.id == v).ok_or_else(u)?;
                let has = m.reasoning_variants.contains(&self.4);
                req.model = Some(mr(v, if has { &self.4 } else { "" }));
            }
            "effort" if v == "default" => req.model = Some(mr(&self.3, "")),
            "effort" if eff.iter().any(|e| e == v) => req.model = Some(mr(&self.3, v)),
            "mode" | "effort" => return Err(u()),
            _ => return Err(inv(format!("unknown config option `{id}`"))),
        }
        Ok(req)
    }
}

async fn bridge_mcp(
    lis: UnixListener,
    s: McpServerStdio,
    cwd: PathBuf,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let (st, _) = tokio::select! { a = lis.accept() => a?, () = stop.cancelled() => return Ok(()) };
    anyhow::ensure!(
        st.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "unexpected MCP peer"
    );
    let mut cmd = Command::new(&s.command);
    cmd.args(s.args)
        .envs(s.env.into_iter().map(|v| (v.name, v.value)))
        .current_dir(cwd);
    cmd.stdin(ProcStdio::piped())
        .stdout(ProcStdio::piped())
        .stderr(ProcStdio::inherit());
    let mut ch = crate::plugin::child_io::GroupChild::spawn(&mut cmd)
        .with_context(|| format!("start {}", s.command.display()))?;
    let (mut rd, mut wr) = st.into_split();
    let (stdout, stdin) = ch.take_stdio();
    let mut ci = stdin.context("missing MCP input")?;
    let mut co = stdout.context("missing MCP output")?;
    let copied = tokio::select! {
        r = tokio::io::copy(&mut rd, &mut ci) => r,
        r = tokio::io::copy(&mut co, &mut wr) => r,
        r = ch.wait() => { anyhow::ensure!(r?.success(), "MCP server exited non-zero"); return Ok(()); }
        () = stop.cancelled() => Ok(0),
    };
    ch.kill_group()?;
    ch.wait().await?;
    copied?;
    Ok(())
}

async fn open_peers(
    url: &str,
    cwd: &Path,
    model: String,
    servers: Vec<McpServer>,
    sid: &str,
    temp_chat: bool,
) -> anyhow::Result<(DropGuard, CancellationToken)> {
    let (mut dir, stop, mut peers) = (None, CancellationToken::new(), Vec::new());
    let guard = stop.clone().drop_guard();
    for srv in servers {
        let mut p = pb::SessionMcpPeer::default();
        let (tr, u, hdrs) = match srv {
            McpServer::Stdio(s) => {
                anyhow::ensure!(
                    s.command.is_absolute(),
                    "MCP command must be an absolute path"
                );
                let d = match &dir {
                    Some(d) => d,
                    None => {
                        let mut b = tempfile::Builder::new();
                        b.prefix("hya-acp-")
                            .permissions(std::fs::Permissions::from_mode(0o700));
                        dir.insert(b.tempdir_in("/tmp")?)
                    }
                };
                let sock = d.path().join(format!(
                    "peer-{}",
                    hya_native_v3_wire::domain::SessionId::new()
                ));
                let lis = UnixListener::bind(&sock)?;
                (p.name, p.socket) = (s.name.clone(), sock.to_string_lossy().into());
                peers.push(p);
                let (cwd, stop, name) = (cwd.to_path_buf(), stop.clone(), s.name.clone());
                tokio::spawn(async move {
                    if let Err(e) = bridge_mcp(lis, s, cwd, stop).await {
                        eprintln!("hya acp: MCP server `{name}`: {e:#}");
                    }
                });
                continue;
            }
            McpServer::Http(s) => {
                p.name = s.name;
                ("http", s.url, s.headers)
            }
            McpServer::Sse(s) => {
                p.name = s.name;
                ("sse", s.url, s.headers)
            }
            _ => anyhow::bail!("unsupported MCP server transport"),
        };
        for h in hdrs {
            p.headers.push(pb::McpHeader {
                name: h.name,
                value: h.value,
            });
        }
        (p.url, p.transport) = (u, tr.into());
        peers.push(p);
    }
    let req = pb::OpenMcpSessionRequest {
        workdir: cwd.to_string_lossy().into(),
        model,
        peers,
        session: sid.into(),
        ephemeral: false,
        temp_chat,
    };
    let mut cli = pb::mcp_client::McpClient::connect(url.to_owned()).await?;
    let mut lease = cli.open_mcp_session(req).await?.into_inner();
    anyhow::ensure!(
        lease.message().await?.is_some(),
        "MCP lease ended before the session was ready"
    );
    let disc = CancellationToken::new();
    let closed = disc.clone();
    tokio::spawn(async move {
        tokio::select! { _ = lease.message() => closed.cancel(), () = stop.cancelled() => {} }
    });
    Ok((guard, disc))
}

/// The daemon serving this database. `hya update` and `hya server restart` replace it with
/// one on a new port, so the URL is re-resolved whenever the cached one stops answering.
#[derive(Default)]
struct Backend {
    spec: Option<daemon::DaemonSpec>,
    url: Mutex<String>,
}
impl Backend {
    /// The URL of the daemon now serving the database. With `start`, launch one when none
    /// runs (as `hya acp` does at startup); otherwise only adopt a daemon started elsewhere.
    async fn live(&self, start: bool) -> Result<String> {
        let cur = lock(&self.url).clone();
        let Some(spec) = &self.spec else {
            return Ok(cur);
        };
        if daemon::probe(&cur, Duration::from_secs(2)).await {
            return Ok(cur);
        }
        let url = if start {
            daemon::start(spec, daemon::START_WAIT)
                .await
                .map_err(|e| Error::internal_error().data(format!("{e:#}")))?
                .discovery
                .url
        } else {
            daemon::running(&spec.db)
                .await
                .ok_or_else(|| Error::internal_error().data("the hya daemon is not running"))?
                .url
        };
        lock(&self.url).clone_from(&url);
        Ok(url)
    }
    async fn sdk(&self, dir: &str) -> Result<Sdk> {
        Sdk::for_local_daemon(self.live(true).await?, dir).map_err(Error::into_internal_error)
    }
}

/// Editor MCP servers attached to a session, kept to reattach them on a new daemon.
struct Peers {
    cwd: PathBuf,
    model: String,
    servers: Vec<McpServer>,
    temp: bool,
    lease: Mutex<(String, DropGuard, CancellationToken)>,
}

struct Session {
    backend: Arc<Backend>,
    sdk: Mutex<(String, Arc<Sdk>)>,
    id: String,
    workdir: PathBuf,
    active: Mutex<Option<CancellationToken>>,
    idle: Arc<Notify>,
    seen: AtomicU64,
    stopping: AtomicBool,
    peers: Option<Peers>,
    config: Mutex<Config>,
    commands: Vec<String>,
    _watch: DropGuard,
}
impl Session {
    fn sdk(&self) -> Arc<Sdk> {
        lock(&self.sdk).1.clone()
    }
    /// Follows the daemon to its current URL. With `peers`, also reattaches editor MCP
    /// servers whose lease ended with a previous daemon.
    async fn rebind(&self, start: bool, peers: bool) -> Result<()> {
        let url = self.backend.live(start).await?;
        {
            let mut s = lock(&self.sdk);
            if s.0 != url {
                let sdk = Sdk::for_local_daemon(&url, s.1.directory())
                    .map_err(Error::into_internal_error)?;
                *s = (url.clone(), Arc::new(sdk));
            }
        }
        let Some(p) = self.peers.as_ref().filter(|_| peers) else {
            return Ok(());
        };
        let (old, closed) = {
            let l = lock(&p.lease);
            (l.0.clone(), l.2.is_cancelled())
        };
        if !closed {
            return Ok(());
        }
        let gone = || Error::new(-32011, "Session MCP connection closed");
        if old == url {
            return Err(gone());
        }
        let (g, d) = open_peers(
            &url,
            &p.cwd,
            p.model.clone(),
            p.servers.clone(),
            &self.id,
            p.temp,
        )
        .await
        .map_err(|e| gone().data(format!("{e:#}")))?;
        *lock(&p.lease) = (url, g, d);
        Ok(())
    }
    fn wm(&self) -> u64 {
        self.seen.load(Relaxed)
    }
    fn send(&self, c: &Editor, u: SessionUpdate) -> Result<()> {
        c.send_notification(SessionNotification::new(self.id.clone(), u))
    }
    fn cancel(&self) {
        if let Some(t) = lock(&self.active).as_ref() {
            t.cancel();
        }
    }
    fn publish(&self, c: &Editor, ev: &pb::StreamEvent) -> Result<()> {
        if ev.seq != 0 && ev.seq <= self.wm() {
            return Ok(());
        }
        if ev.session.is_empty() || ev.session == self.id {
            match &ev.payload {
                Some(P::SessionUpdated(u)) => {
                    if let Some(t) = &u.title {
                        self.send(
                            c,
                            SessionUpdate::SessionInfoUpdate(
                                SessionInfoUpdate::new().title(t.clone()),
                            ),
                        )?;
                    }
                    if u.permission_mode.is_some() || u.model.is_some() {
                        let mut cfg = lock(&self.config);
                        if let Some(m) = &u.permission_mode {
                            cfg.2.clone_from(m);
                        }
                        if let Some(m) = &u.model {
                            let (id, ef) = m.split_once('#').unwrap_or((m, ""));
                            (cfg.3, cfg.4) = (id.into(), ef.into());
                        }
                        self.seen.fetch_max(ev.seq, Relaxed);
                        if let Some(m) = &u.permission_mode {
                            self.send(
                                c,
                                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(m.clone())),
                            )?;
                        }
                        self.send(
                            c,
                            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
                                cfg.views().1,
                            )),
                        )?;
                    }
                }
                Some(P::TodoUpdated(t)) => self.send(c, plan(&t.items))?,
                _ => {}
            }
        }
        self.seen.fetch_max(ev.seq, Relaxed);
        Ok(())
    }
    fn stop_notice(&self, c: &Editor, w: u8, s: &pb::ServerStopping) -> Result<()> {
        if (w & 4) != 0 && !self.stopping.swap(true, Relaxed) {
            let n = Notice::new(NoticeSeverity::Warning, "The hya daemon is stopping")
                .description(&*s.reason);
            self.send(c, SessionUpdate::Notice(n))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Agent {
    backend: Arc<Backend>,
    model: Option<String>,
    temp: bool,
    client: OnceLock<ClientCapabilities>,
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    shutdown: CancellationToken,
    work: TaskTracker,
}
impl Agent {
    fn ready(&self) -> Result<&ClientCapabilities> {
        self.client.get().ok_or_else(Error::invalid_request)
    }
    fn session(&self, id: &SessionId) -> Result<Arc<Session>> {
        self.ready()?;
        lock(&self.sessions)
            .get(id)
            .cloned()
            .ok_or_else(|| unk(&id.0))
    }
    fn initialize(&self, req: InitializeRequest) -> Result<InitializeResponse> {
        self.client
            .set(req.client_capabilities)
            .map_err(|_| Error::invalid_request())?;
        let s = SessionCapabilities::new()
            .list(SessionListCapabilities::new())
            .delete(SessionDeleteCapabilities::new())
            .resume(SessionResumeCapabilities::new())
            .close(SessionCloseCapabilities::new())
            .fork((!self.temp).then(SessionForkCapabilities::new));
        let p = PromptCapabilities::new().image(true).embedded_context(true);
        let m = McpCapabilities::new().http(true).sse(true);
        let caps = AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(p)
            .mcp_capabilities(m)
            .session_capabilities(s);
        let info = Implementation::new("hya", crate::version::VERSION);
        Ok(InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(info)
            .agent_capabilities(caps))
    }
    fn prompt(&self, req: PromptRequest, rp: Responder<PromptResponse>, c: Editor) -> Result<()> {
        let prep = (|| -> Result<_> {
            let s = self.session(&req.session_id)?;
            let kind = prompt_turn(req.prompt, &s.commands)?;
            let (wants, cancel) = (
                self.ready().map_or(0, wants_of),
                self.shutdown.child_token(),
            );
            let mut a = lock(&s.active);
            if a.is_some() {
                return Err(Error::new(-32010, "Session is busy"));
            }
            *a = Some(cancel.clone());
            Ok((s.clone(), kind, wants, cancel))
        })();
        let (s, kind, wants, cancel) = match prep {
            Ok(v) => v,
            Err(e) => return rp.respond_with_error(e),
        };
        self.work.spawn(async move {
            let rc = rp.cancellation();
            let run = async {
                s.rebind(true, true).await?;
                run_turn(&s, c, kind, wants, &cancel).await
            };
            tokio::pin!(run);
            let r = tokio::select! { r = &mut run => r, () = rc.cancelled() => { cancel.cancel(); run.await } };
            let mut a = lock(&s.active);
            let _ = rp.respond_with_result(r.map(PromptResponse::new));
            a.take();
            s.idle.notify_one();
        });
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    async fn open<R: agent_client_protocol::JsonRpcResponse>(
        &self,
        cwd: &Path,
        servers: Vec<McpServer>,
        existing: Option<&str>,
        fork: bool,
        do_replay: bool,
        rp: Responder<R>,
        c: Editor,
        mk: impl FnOnce(String, SessionModeState, Vec<SessionConfigOption>) -> R,
    ) -> Result<()> {
        let opened = self
            .build_session(cwd, servers, existing, fork, do_replay)
            .await;
        let (sess, modes, opts, rep, cmds, st, stop, w) = match opened {
            Ok(v) => v,
            Err(e) => return rp.respond_with_error(e),
        };
        for u in rep {
            sess.send(&c, u)?;
        }
        rp.respond(mk(sess.id.clone(), modes, opts))?;
        sess.send(
            &c,
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(cmds)),
        )?;
        let weak = Arc::downgrade(&sess);
        if let Some(p) = lock(&self.sessions).insert(SessionId::new(sess.id.clone()), sess) {
            p.cancel();
        }
        self.work.spawn(watch_run(weak, st, c, w, stop));
        Ok(())
    }
    #[allow(clippy::type_complexity)]
    async fn build_session(
        &self,
        cwd: &Path,
        servers: Vec<McpServer>,
        existing: Option<&str>,
        fork: bool,
        do_replay: bool,
    ) -> Result<(
        Arc<Session>,
        SessionModeState,
        Vec<SessionConfigOption>,
        Vec<SessionUpdate>,
        Vec<AvailableCommand>,
        Live<'static>,
        CancellationToken,
        u8,
    )> {
        let wants = wants_of(self.ready()?);
        if fork && self.temp {
            return Err(Error::method_not_found());
        }
        let bad = || inv("cwd must be an existing absolute directory");
        cwd.is_absolute().then_some(()).ok_or_else(bad)?;
        let canon = tokio::fs::canonicalize(cwd).await.map_err(|_| bad())?;
        tokio::fs::metadata(&canon)
            .await
            .is_ok_and(|m| m.is_dir())
            .then_some(())
            .ok_or_else(bad)?;
        crate::admin::preflight_trust(&canon, None).map_err(|e| inv(e.to_string()))?;
        let dir = canon.to_str().ok_or_else(Error::invalid_params)?;
        let url = self.backend.live(true).await?;
        let sdk = Arc::new(Sdk::for_local_daemon(&url, dir).map_err(Error::into_internal_error)?);
        let (id, created, replace) = match (existing, fork) {
            (Some(id), true) => (sok(id, sdk.fork_session(id).await)?.id, true, true),
            (Some(id), false) => (id.to_owned(), false, true),
            (None, _) => {
                let req = pb::CreateSessionRequest {
                    workdir: Some(dir.into()),
                    model: self.model.clone().unwrap_or_default(),
                    ephemeral: true,
                    temp_chat: self.temp,
                    ..Default::default()
                };
                (ok(sdk.create_session(req).await)?.id, true, false)
            }
        };
        let res = async {
            let info = sok(&id, sdk.get_session(&id).await)?;
            let stream = ok(sdk.stream_session(&id, info.last_seq).await)?;
            let cfg = Config::read(&sdk, &info).await?;
            let (sr, ir) = (sdk.as_ref(), id.as_str());
            let raw = paginate(
                |p| async move { sr.list_session_commands(ir, &p).await },
                |r| (r.commands, r.page),
            )
            .await?;
            let (mut cmds, mut names) = (Vec::new(), Vec::new());
            for c in raw {
                let i = ne(&c.argument_hint)
                    .map(|h| AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(h)));
                names.push(c.name.clone());
                cmds.push(AvailableCommand::new(c.name, c.description).input(i));
            }
            let ((modes, opts), workdir) = (cfg.views(), PathBuf::from(info.workdir));
            let mut replay = Vec::new();
            if do_replay {
                let mut u = Updates(workdir.clone(), HashMap::new(), HashMap::new());
                let msgs = paginate(
                    |p| async move { sr.list_messages_page(ir, &p).await },
                    |r| (r.messages, r.page),
                )
                .await?;
                for m in &msgs {
                    replay.extend(u.message(m));
                }
                let todo = ok(sdk.todo(&id).await)?;
                if !todo.items.is_empty() {
                    replay.push(plan(&todo.items));
                }
            }
            let has_p = !servers.is_empty();
            let peers = if replace || has_p {
                let model = self.model.clone().unwrap_or_default();
                let (g, d) =
                    open_peers(&url, &canon, model.clone(), servers.clone(), &id, self.temp)
                        .await
                        .map_err(|e| peers(&e))?;
                has_p.then(|| Peers {
                    cwd: canon.clone(),
                    model,
                    servers,
                    temp: self.temp,
                    lease: Mutex::new((url.clone(), g, d)),
                })
            } else {
                None
            };
            let stop = self.shutdown.child_token();
            let sess = Arc::new(Session {
                workdir,
                backend: self.backend.clone(),
                sdk: Mutex::new((url.clone(), sdk.clone())),
                id: id.clone(),
                active: Mutex::default(),
                idle: Arc::default(),
                seen: AtomicU64::new(info.last_seq),
                stopping: AtomicBool::default(),
                peers,
                commands: names,
                config: Mutex::new(cfg),
                _watch: stop.clone().drop_guard(),
            });
            Ok((sess, modes, opts, replay, cmds, stream, stop, wants))
        }
        .await;
        if res.is_err() && created {
            let _ = sdk.delete_session(&id).await;
        }
        res
    }
    async fn list(&self, req: ListSessionsRequest) -> Result<ListSessionsResponse> {
        self.ready()?;
        let sdk = self.backend.sdk("").await?;
        let page = pb::PageRequest {
            cursor: req.cursor.unwrap_or_default(),
            limit: 100,
        };
        let cwd = match req.cwd {
            Some(c) => Some(tokio::fs::canonicalize(&c).await.unwrap_or(c)),
            None => None,
        };
        let resp = ok(match &cwd {
            Some(c) => match ok(sdk.resolve_project(&c.to_string_lossy()).await)? {
                Some(p) => sdk.list_project_sessions(&p.id, Some(page)).await,
                None => return Ok(ListSessionsResponse::new(Vec::new())),
            },
            None => sdk.list_sessions(Some(page)).await,
        })?;
        let mut out = Vec::new();
        for s in resp.sessions {
            let keep = s.parent.is_empty() && !s.ephemeral && !s.temp_chat;
            if keep && cwd.as_ref().is_none_or(|c| Path::new(&s.workdir) == c) {
                let ts = s
                    .time_updated
                    .and_then(|t| serde_json::to_value(t).ok())
                    .and_then(|v| v.as_str().map(str::to_owned));
                out.push(
                    SessionInfo::new(s.id, s.workdir)
                        .title(ne(&s.title))
                        .updated_at(ts),
                );
            }
        }
        let next = resp.page.filter(|p| p.has_more).map(|p| p.next_cursor);
        Ok(ListSessionsResponse::new(out).next_cursor(next))
    }
    async fn configure(
        &self,
        id: &SessionId,
        opt: Option<&str>,
        val: SessionConfigOptionValue,
        c: &Editor,
    ) -> Result<Vec<SessionConfigOption>> {
        let s = self.session(id)?;
        s.rebind(true, false).await?;
        let sdk = s.sdk();
        let refi = if opt == Some("effort") {
            Some(ok(sdk.get_session(&s.id).await)?)
        } else {
            None
        };
        let req = {
            let mut cfg = lock(&s.config);
            if let Some(i) = &refi
                && i.last_seq >= s.wm()
            {
                cfg.follow(i);
            }
            cfg.update(&s.id, opt.unwrap_or("mode"), &val)?
        };
        let info = ok(sdk.update_session(req).await)?;
        let mut cfg = lock(&s.config);
        let prev = cfg.2.clone();
        if info.last_seq >= s.wm() {
            cfg.follow(&info);
        }
        let opts = cfg.views().1;
        if cfg.2 != prev && opt.is_some() {
            s.send(
                c,
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(cfg.2.clone())),
            )?;
        }
        if opt.is_none() {
            s.send(
                c,
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(opts.clone())),
            )?;
        }
        Ok(opts)
    }
}

async fn watch_run(
    session: Weak<Session>,
    stream: Live<'static>,
    c: Editor,
    w: u8,
    stop: CancellationToken,
) {
    let body = async {
        let Some(id) = session.upgrade().map(|t| t.id.clone()) else {
            return;
        };
        let (mut live, mut refi) = (Some(stream), None::<pb::SessionInfo>);
        loop {
            let Some((mut since, sdk)) = session.upgrade().map(|t| (t.wm(), t.sdk())) else {
                return;
            };
            let caught = loop {
                match next_events(&sdk, &id, since).await {
                    Ok(None) => break true,
                    Err(_) => break false,
                    Ok(Some((next, evs))) => {
                        for ev in evs {
                            if when_idle(&session, |t| t.publish(&c, &ev))
                                .await
                                .transpose()
                                .is_err()
                            {
                                return;
                            }
                        }
                        since = next;
                        when_idle(&session, |t| t.seen.fetch_max(since, Relaxed)).await;
                    }
                }
            };
            if let Some(mut s) = live.take().filter(|_| caught) {
                if let Some(i) = refi.take() {
                    when_idle(&session, |t| {
                        if i.last_seq >= t.wm() {
                            lock(&t.config).follow(&i);
                        }
                    })
                    .await;
                }
                while let Some(Ok(fr)) = s.next().await {
                    let Some(ev) = ev_of(fr) else { break };
                    let r = match &ev.payload {
                        Some(P::ServerStopping(st)) => session
                            .upgrade()
                            .map_or(Ok(()), |t| t.stop_notice(&c, w, st)),
                        _ => when_idle(&session, |t| t.publish(&c, &ev))
                            .await
                            .unwrap_or(Ok(())),
                    };
                    if r.is_err() {
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            refi = match sdk.get_session(&id).await {
                Ok(i) => Some(i),
                Err(SdkError::Api { code, .. }) if miss(&code) => return,
                Err(_) => {
                    // A restarted daemon (`hya update`) listens elsewhere; follow it.
                    if let Some(t) = session.upgrade() {
                        let _ = t.rebind(false, false).await;
                    }
                    continue;
                }
            };
            let Some(since) = session.upgrade().map(|t| t.wm()) else {
                return;
            };
            live = sdk.stream_session(&id, since).await.ok();
            if live.is_some()
                && let Some(t) = session.upgrade()
            {
                t.stopping.store(false, Relaxed);
            }
        }
    };
    tokio::select! { () = stop.cancelled() => {} () = body => {} }
}
async fn when_idle<T>(s: &Weak<Session>, f: impl FnOnce(&Session) -> T) -> Option<T> {
    loop {
        let idle = {
            let t = s.upgrade()?;
            if lock(&t.active).is_none() {
                return Some(f(&t));
            }
            t.idle.clone().notified_owned()
        };
        idle.await;
    }
}

fn tool_kind(n: &str) -> ToolKind {
    match n {
        "read" => ToolKind::Read,
        "write" | "edit" => ToolKind::Edit,
        "bash" => ToolKind::Execute,
        "grep" => ToolKind::Search,
        "todo" => ToolKind::Think,
        "webfetch" | "websearch" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

fn prompt_turn(
    blocks: Vec<ContentBlock>,
    cmds: &[String],
) -> Result<pb::create_turn_request::Kind> {
    let (mut text, mut atts) = (String::new(), Vec::new());
    let attach = |name, mime, data: &str, uri: Option<String>| -> Result<pb::PromptAttachment> {
        let data = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| inv(format!("image data: {e}")))?;
        let path = uri
            .as_deref()
            .and_then(|u| u.strip_prefix("file://"))
            .unwrap_or_default()
            .into();
        Ok(pb::PromptAttachment {
            name,
            mime,
            data,
            path,
        })
    };
    let fname = |u: &str| u.rsplit('/').next().unwrap_or(u).to_owned();
    for b in blocks {
        match b {
            ContentBlock::Text(c) => text.push_str(&c.text),
            ContentBlock::ResourceLink(l) => {
                let _ = write!(text, " [{}]({}) ", l.name, l.uri);
            }
            ContentBlock::Image(i) => {
                let n = i
                    .uri
                    .as_deref()
                    .map_or_else(|| format!("image-{}", atts.len() + 1), fname);
                atts.push(attach(n, i.mime_type, &i.data, i.uri)?);
            }
            ContentBlock::Resource(r) => match r.resource {
                EmbeddedResourceResource::TextResourceContents(t) => {
                    let _ = write!(
                        text,
                        "\n<resource uri=\"{}\">\n{}\n</resource>\n",
                        t.uri, t.text
                    );
                }
                EmbeddedResourceResource::BlobResourceContents(b)
                    if b.mime_type
                        .as_deref()
                        .is_some_and(|m| m.starts_with("image/")) =>
                {
                    atts.push(attach(
                        fname(&b.uri),
                        b.mime_type.unwrap_or_default(),
                        &b.blob,
                        Some(b.uri),
                    )?);
                }
                _ => return Err(inv("only text and image resources can be embedded")),
            },
            _ => return Err(inv("audio prompts are not supported")),
        }
    }
    if atts.is_empty()
        && let Some(rest) = text.trim_start().strip_prefix('/')
    {
        let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if cmds.iter().any(|c| c == name) {
            let mut cmd = pb::CommandTurn::default();
            (cmd.command, cmd.arguments) = (name.into(), args.trim().into());
            return Ok(pb::create_turn_request::Kind::Command(cmd));
        }
    }
    Ok(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
        text,
        attachments: atts,
    }))
}

async fn run_turn(
    session: &Session,
    client: Editor,
    kind: pb::create_turn_request::Kind,
    wants: u8,
    cancel: &CancellationToken,
) -> Result<StopReason> {
    let sdk = session.sdk();
    let (sid, wm) = (&session.id, session.wm());
    let mut live = ok(sdk.stream_session(sid, wm).await)?;
    let (mut seen, mut not_ans, mut backoff) = (wm, HashSet::new(), BUSY_MS.as_slice());
    let turn = 'admit: loop {
        for delay in backoff.iter().map(Some).chain([None]) {
            if cancel.is_cancelled() {
                return Ok(StopReason::Cancelled);
            }
            match sdk.create_turn(sid, kind.clone()).await {
                Ok(t) => break 'admit t,
                Err(SdkError::Api { code, .. }) if code == "session_busy" => {}
                Err(e) => return Err(api(e)),
            }
            let Some(&ms) = delay else { break };
            tokio::select! { () = cancel.cancelled() => return Ok(StopReason::Cancelled), () = tokio::time::sleep(Duration::from_millis(ms)) => {} }
        }
        backoff = &[];
        let poll = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(poll);
        loop {
            let fr = tokio::select! { () = cancel.cancelled() => return Ok(StopReason::Cancelled), () = &mut poll => break, f = live.next() => f };
            let Some(ev) = (match fr {
                Some(Ok(f)) => ev_of(f),
                _ => {
                    live = ok(sdk.stream_session(sid, seen).await)?;
                    tokio::select! { () = cancel.cancelled() => return Ok(StopReason::Cancelled), () = &mut poll => {} }
                    None
                }
            }) else {
                break;
            };
            seen = seen.max(ev.seq);
            match ev.payload {
                Some(P::MessageStarted(m)) if m.role != Role::Assistant as i32 => {
                    not_ans.insert(m.message);
                }
                Some(P::SessionReverted(_)) => break,
                Some(P::MessageFinished(m))
                    if m.finish != FinishReason::ToolCalls as i32
                        && !not_ans.contains(&m.message) =>
                {
                    break;
                }
                _ => {}
            }
        }
    };
    let mut out = Output(
        session,
        client,
        turn.id.clone(),
        false,
        SessionMirror::from_messages(Vec::new(), wm),
        Updates(session.workdir.clone(), HashMap::new(), HashMap::new()),
        wants,
        HashSet::new(),
        FuturesUnordered::new(),
        crate::headless::Asks::new(sid.clone()),
        None,
    );
    let res = async {
        out.replay().await?;
        out.drive(live, cancel).await
    }
    .await;
    if res.is_err() {
        let _ = sdk.cancel_matching_turn(sid, &turn.id).await;
    }
    res
}

struct Output<'a>(
    &'a Session,
    Editor,
    String,
    bool,
    SessionMirror,
    Updates,
    u8,
    HashSet<String>,
    FuturesUnordered<BoxFuture<'a, Result<()>>>,
    crate::headless::Asks,
    Option<UsageUpdate>,
);
impl Output<'_> {
    async fn drive(
        &mut self,
        mut live: Live<'_>,
        cancel: &CancellationToken,
    ) -> Result<StopReason> {
        let sdk = self.0.sdk();
        let (sid, turn, mut cancelling) = (self.0.id.clone(), self.2.clone(), false);
        loop {
            let wait = sdk.wait_turn(&sid, &turn, Duration::from_millis(350));
            tokio::pin!(wait);
            let mut reconn = false;
            let info = loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled(), if !cancelling => { cancelling = true; ok(sdk.cancel_matching_turn(&sid, &turn).await)?; }
                    Some(r) = self.8.next(), if !self.8.is_empty() => r?,
                    info = &mut wait => break ok(info)?,
                    f = live.next(), if !reconn => match f.and_then(|r| r.ok()).map(ev_of) {
                        Some(Some(e)) => self.event(e).await?,
                        Some(None) => { self.resync(); self.replay().await?; }
                        None => { self.resync(); reconn = true; }
                    }
                }
            };
            if let Ok(TurnState::Finished | TurnState::Cancelled | TurnState::Failed) =
                TurnState::try_from(info.state)
            {
                self.replay().await?;
                // A side call or descendant may have recorded cost after the latest
                // context update. Refresh from the projection, not the event stream.
                if let Some(mut usage) = self.10.take()
                    && let Ok(session) = sdk.get_session(&sid).await
                {
                    let cost = session.total_cost.map(|c| Cost::new(c.amount, "USD"));
                    if usage.cost != cost {
                        usage.cost = cost;
                        self.0.send(&self.1, SessionUpdate::UsageUpdate(usage))?;
                    }
                }
                if cancelling || cancel.is_cancelled() || info.state == TurnState::Cancelled as i32
                {
                    return Ok(StopReason::Cancelled);
                }
                if info.state == TurnState::Failed as i32 {
                    return Err(failed_turn(info.error_code, info.error_message));
                }
                let len = info.finish == FinishReason::Length as i32;
                return Ok(if len {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                });
            }
            if reconn {
                live = ok(sdk.stream_session(&sid, self.4.last_seq).await)?;
                self.replay().await?;
            }
            if self.3 && !cancelling {
                for a in ok(sdk.list_interactions().await)? {
                    if self.9.belongs(&sdk, &a.session).await {
                        self.ask(a);
                    }
                }
            }
        }
    }
    fn resync(&mut self) {
        let f = pb::stream_frame::Frame::Resync(pb::ResyncFrame {
            last_seq: self.4.last_seq,
        });
        self.4.apply(&pb::StreamFrame { frame: Some(f) });
    }
    async fn replay(&mut self) -> Result<()> {
        while let Some((next, evs)) =
            ok(next_events(&self.0.sdk(), &self.0.id, self.4.last_seq).await)?
        {
            for ev in evs {
                self.event(ev).await?;
            }
            self.4.last_seq = next;
        }
        Ok(())
    }
    async fn event(&mut self, ev: pb::StreamEvent) -> Result<()> {
        if ev.seq != 0 && ev.seq <= self.4.last_seq {
            return Ok(());
        }
        match &ev.payload {
            Some(P::MessageStarted(m)) if m.message == self.2 => self.3 = true,
            Some(P::PermissionRequested(p)) if self.3 => {
                if let Some(a) = &p.interaction {
                    self.ask(a.clone());
                }
            }
            Some(P::QuestionRequested(q)) if self.3 => {
                if let Some(a) = &q.interaction {
                    self.ask(a.clone());
                }
            }
            _ => {}
        }
        let own = ev.session.is_empty() || ev.session == self.0.id;
        if let Some(P::ServerStopping(s)) = &ev.payload {
            self.0.stop_notice(&self.1, self.6, s)?;
        }
        self.0.publish(&self.1, &ev)?;
        if !self.3 {
            self.4.last_seq = self.4.last_seq.max(ev.seq);
            return Ok(());
        }
        if let Some(P::TokensRecorded(t)) = &ev.payload
            && own
            && !t.message.is_empty()
        {
            let sz = lock(&self.0.config).cur().map_or(0, |m| m.context_limit);
            if let Some(u) = t.usage.as_ref().filter(|_| sz > 0) {
                let used = u.input + u.cache_read + u.cache_write + u.output;
                let cost = self
                    .0
                    .sdk()
                    .get_session(&self.0.id)
                    .await
                    .ok()
                    .and_then(|s| s.total_cost)
                    .map(|c| Cost::new(c.amount, "USD"));
                let usage = UsageUpdate::new(used, sz).cost(cost);
                self.10 = Some(usage.clone());
                self.0.send(&self.1, SessionUpdate::UsageUpdate(usage))?;
            }
        }
        let frame = pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(ev)),
        };
        self.4.apply(&frame);
        let Some(pb::stream_frame::Frame::Event(ev)) = &frame.frame else {
            return Ok(());
        };
        if let Some(P::CompactionApplied(c)) = &ev.payload
            && own
            && (self.6 & 2) != 0
        {
            let mut sum = String::new();
            if let Some(m) = self.4.message(&c.message) {
                for p in &m.parts {
                    if let Some(pb::part_info::Kind::Text(t)) = &p.kind {
                        sum.push_str(&t.text);
                    }
                }
            }
            let id = ne(&c.message).unwrap_or_else(|| ev.seq.to_string());
            let mut u = CompactionUpdate::new(id, CompactionStatus::Completed);
            if !sum.is_empty() {
                u = u.summary(vec![sum.into()]);
            }
            self.0.send(&self.1, SessionUpdate::CompactionUpdate(u))?;
        }
        let mid = match &ev.payload {
            Some(P::PartStarted(p)) => &p.message,
            Some(P::PartAppended(p)) => &p.message,
            Some(P::PartReplaced(p)) => &p.message,
            Some(P::PartsAdded(p)) => &p.message,
            Some(P::ToolStateChanged(p)) => &p.message,
            _ => return Ok(()),
        };
        if let Some(msg) = self.4.message(mid)
            && msg.role == Role::Assistant as i32
        {
            for u in self.5.message(msg) {
                self.0.send(&self.1, u)?;
            }
        }
        Ok(())
    }
    fn ask(&mut self, a: pb::Interaction) {
        if self.7.insert(a.id.clone()) {
            self.8
                .push(answer_ask(self.0, self.1.clone(), (self.6 & 1) != 0, a).boxed());
        }
    }
}

async fn answer_ask(s: &Session, c: Editor, elicit: bool, ask: pb::Interaction) -> Result<()> {
    let resp = if ask.r#type == InteractionType::Permission as i32 {
        let p = serde_json::to_value(&ask.payload).unwrap_or_default();
        let mut title = ask.title.clone();
        if let Some(g) = &ask.group {
            let mut subjs = Vec::new();
            for m in &g.sample_members {
                let pv = (m.action == "external_directory")
                    .then(|| serde_json::to_value(&m.input).ok())
                    .flatten();
                let x = js(pv.as_ref(), "path")
                    .and_then(ne)
                    .unwrap_or_else(|| m.resource.clone());
                if !x.is_empty() && !subjs.contains(&x) {
                    subjs.push(x);
                }
            }
            title = format!("{title} · {} calls · {}", g.member_count, g.group_pattern);
            if !subjs.is_empty() {
                let _ = write!(title, " · Subjects: {}", subjs.join(", "));
            }
        }
        let f = ask_fields(
            js(Some(&p), "action"),
            js(Some(&p), "resource"),
            js(Some(&p), "tool").unwrap_or_default(),
            p.get("input"),
        )
        .title(title);
        let call = ToolCallUpdate::new(js(Some(&p), "callId").unwrap_or(&ask.id).to_owned(), f);
        let mut opts = Vec::new();
        if let Some(g) = &ask.group {
            for &(id, l, sc) in &GROUP_ALLOW {
                if g.available_scopes.contains(&(sc as i32)) {
                    let k = if sc == ASc::Always {
                        PermissionOptionKind::AllowAlways
                    } else {
                        PermissionOptionKind::AllowOnce
                    };
                    opts.push(PermissionOption::new(id, l, k));
                }
            }
            opts.push(PermissionOption::new(
                "deny_group",
                "Deny group",
                PermissionOptionKind::RejectOnce,
            ));
        } else {
            opts.push(PermissionOption::new(
                "allow",
                "Allow once",
                PermissionOptionKind::AllowOnce,
            ));
            if p["always"].as_array().is_some_and(|a| !a.is_empty()) {
                opts.push(PermissionOption::new(
                    "always",
                    "Always allow",
                    PermissionOptionKind::AllowAlways,
                ));
            }
            opts.push(PermissionOption::new(
                "deny",
                "Reject once",
                PermissionOptionKind::RejectOnce,
            ));
        }
        let sel = match c
            .send_request(RequestPermissionRequest::new(s.id.clone(), call, opts))
            .block_task()
            .await
            .map(|r| r.outcome)
        {
            Ok(RequestPermissionOutcome::Selected(x)) => x.option_id.0,
            _ => "deny".into(),
        };
        if let Some(g) = &ask.group {
            let sc = GROUP_ALLOW.iter().find_map(|&(id, _, sc)| {
                (sel.as_ref() == id && g.available_scopes.contains(&(sc as i32))).then_some(sc)
            });
            let dec = if sc.is_some() {
                PGD::Allow
            } else {
                PGD::DenyGroup
            } as i32;
            R::PermissionGroup(pb::PermissionGroupResponse {
                decision: dec,
                scope: sc.map_or(0, |x| x as i32),
                budget: None,
            })
        } else {
            R::Permission(pb::PermissionResponse {
                allowed: matches!(sel.as_ref(), "allow" | "always"),
                persist: sel.as_ref() == "always",
            })
        }
    } else {
        question_response(&s.id, &c, elicit, &ask).await?
    };
    let r = match resp {
        R::PermissionGroup(g) => s.sdk().respond_permission_group(&ask, g).await,
        r => s.sdk().respond_interaction(&ask.id, r).await,
    };
    match r {
        Ok(_) => Ok(()),
        Err(SdkError::Api { code, .. }) if code == "not_found" => Ok(()),
        Err(e) => Err(api(e)),
    }
}

async fn question_response(
    session: &str,
    editor: &Editor,
    elicit: bool,
    ask: &pb::Interaction,
) -> Result<R> {
    let mut payload = serde_json::to_value(&ask.payload).map_err(Error::into_internal_error)?;
    let questions: Vec<QuestionInfo> = if let Some(questions) = payload.get_mut("questions") {
        serde_json::from_value(questions.take()).map_err(Error::into_internal_error)?
    } else {
        vec![QuestionInfo {
            question: ask.title.clone(),
            header: ask.detail.clone(),
            options: ask
                .options
                .iter()
                .map(|label| QuestionOption {
                    label: label.clone(),
                    description: String::new(),
                })
                .collect(),
            multiple: None,
            custom: None,
            default: None,
        }]
    };
    let answers = if elicit {
        form_answers(session, editor, &ask.title, &questions).await
    } else if questions
        .iter()
        .all(|q| !q.options.is_empty() && q.multiple != Some(true))
    {
        choose_answers(session, editor, &ask.id, &questions).await
    } else {
        return Ok(R::Question(pb::QuestionResponse {
            rejected: true,
            unsupported_reason: "ACP client does not advertise `elicitation.form`, which is required to display free-text or multi-select questions".into(),
            ..Default::default()
        }));
    };
    Ok(match answers {
        Some(answers) => R::QuestionBatch(pb::QuestionBatchResponse { answers }),
        None => R::Question(pb::QuestionResponse {
            rejected: true,
            ..Default::default()
        }),
    })
}

async fn form_answers(
    session: &str,
    editor: &Editor,
    title: &str,
    questions: &[QuestionInfo],
) -> Option<Vec<pb::QuestionAnswer>> {
    // ACP v1 serializes properties in key order.
    let width = questions.len().saturating_sub(1).to_string().len();
    let question_key = |i| format!("q{i:0width$}");
    let mut schema = ElicitationSchema::new();
    for (i, q) in questions.iter().enumerate() {
        let key = question_key(i);
        let mut description = q.header.clone();
        for option in &q.options {
            if !option.description.is_empty() {
                let _ = write!(description, "\n{}: {}", option.label, option.description);
            }
        }
        let description = ne(description.trim());
        let custom = q.custom == Some(true);
        if q.options.is_empty() {
            let field = StringPropertySchema::new()
                .title(q.question.clone())
                .description(description)
                .default_value(q.default.clone());
            schema = schema.property(key, field, q.default.is_none());
        } else {
            let labels = q.options.iter().map(|o| o.label.clone()).collect();
            if q.multiple == Some(true) {
                let field = MultiSelectPropertySchema::new(labels)
                    .title(q.question.clone())
                    .description(description);
                schema = schema.property(key.clone(), field, !custom);
            } else {
                let field = StringPropertySchema::new()
                    .title(q.question.clone())
                    .description(description)
                    .enum_values(labels);
                schema = schema.property(key.clone(), field, !custom);
            }
            if custom {
                let field =
                    StringPropertySchema::new().title(format!("{} (other / custom)", q.question));
                schema = schema.property(format!("{key}_custom"), field, false);
            }
        }
    }
    let form = ElicitationFormMode::new(ElicitationSessionScope::new(session.to_owned()), schema);
    let message = if questions.len() == 1 {
        title.to_owned()
    } else {
        "Answer the agent's questions".into()
    };
    let response = editor
        .send_request(CreateElicitationRequest::new(form, message))
        .block_task()
        .await;
    match response.map(|r| r.action) {
        Ok(ElicitationAction::Accept(a)) => {
            let mut content = a.content.unwrap_or_default();
            questions
                .iter()
                .enumerate()
                .map(|(i, q)| {
                    use ElicitationContentValue::{String as Text, StringArray};
                    let key = question_key(i);
                    let select = !q.options.is_empty();
                    if select
                        && q.custom == Some(true)
                        && let Some(Text(text)) = content.remove(&format!("{key}_custom"))
                        && let Some(text) = ne(text.trim())
                    {
                        return Some(pb::QuestionAnswer { labels: vec![text] });
                    }
                    let multiple = select && q.multiple == Some(true);
                    let labels = match content.remove(&key) {
                        Some(StringArray(mut labels)) if multiple => {
                            let mut seen = HashSet::new();
                            labels.retain(|label| seen.insert(label.clone()));
                            labels
                        }
                        Some(Text(text)) if !text.is_empty() => vec![text],
                        None | Some(Text(_)) if !select => Vec::new(),
                        None if multiple => Vec::new(),
                        _ => return None,
                    };
                    if select
                        && labels
                            .iter()
                            .any(|label| !q.options.iter().any(|o| o.label == *label))
                    {
                        return None;
                    }
                    Some(pb::QuestionAnswer { labels })
                })
                .collect()
        }
        _ => None,
    }
}

async fn choose_answers(
    session: &str,
    editor: &Editor,
    request: &str,
    questions: &[QuestionInfo],
) -> Option<Vec<pb::QuestionAnswer>> {
    let mut answers = Vec::with_capacity(questions.len());
    for (i, q) in questions.iter().enumerate() {
        let mut options: Vec<_> = q
            .options
            .iter()
            .enumerate()
            .map(|(j, o)| {
                PermissionOption::new(
                    format!("opt_{j}"),
                    o.label.clone(),
                    PermissionOptionKind::AllowOnce,
                )
            })
            .collect();
        options.push(PermissionOption::new(
            "cancel",
            "Cancel",
            PermissionOptionKind::RejectOnce,
        ));
        let call = ToolCallUpdate::new(
            format!("{request}:q{i}"),
            ToolCallUpdateFields::new().title(q.question.clone()),
        );
        let response = editor
            .send_request(RequestPermissionRequest::new(
                session.to_owned(),
                call,
                options,
            ))
            .block_task()
            .await
            .ok()?;
        let RequestPermissionOutcome::Selected(selected) = response.outcome else {
            return None;
        };
        let index = selected
            .option_id
            .0
            .strip_prefix("opt_")?
            .parse::<usize>()
            .ok()?;
        answers.push(pb::QuestionAnswer {
            labels: vec![q.options.get(index)?.label.clone()],
        });
    }
    Some(answers)
}

struct Updates(PathBuf, HashMap<String, usize>, HashMap<String, i32>);
impl Updates {
    fn message(&mut self, msg: &pb::MessageInfo) -> Vec<SessionUpdate> {
        let user = msg.role == Role::User as i32;
        if !user && msg.role != Role::Assistant as i32 {
            return Vec::new();
        }
        msg.parts
            .iter()
            .filter_map(|p| self.part(&msg.id, user, p))
            .collect()
    }
    fn part(&mut self, mid: &str, user: bool, part: &pb::PartInfo) -> Option<SessionUpdate> {
        let ch = |b: ContentBlock| ContentChunk::new(b).message_id(MessageId::new(mid));
        let mut delta = |id: &str, text: &str| {
            let p = self.1.entry(id.into()).or_default();
            let d = text.get(*p..).filter(|d| !d.is_empty())?;
            *p = text.len();
            Some(ch(d.to_owned().into()))
        };
        Some(match part.kind.as_ref()? {
            pb::part_info::Kind::Text(t) => {
                let c = delta(&part.id, &t.text)?;
                if user {
                    SessionUpdate::UserMessageChunk(c)
                } else {
                    SessionUpdate::AgentMessageChunk(c)
                }
            }
            pb::part_info::Kind::Reasoning(r) if !user => {
                SessionUpdate::AgentThoughtChunk(delta(&part.id, &r.text)?)
            }
            pb::part_info::Kind::Attachment(a) if user => {
                if self.1.insert(part.id.clone(), 0).is_some() {
                    return None;
                }
                let blk = if a.path.is_empty() {
                    let lbl = if a.mime.is_empty() {
                        format!("[Image: {}]", a.name)
                    } else {
                        format!("[Image: {} ({})]", a.name, a.mime)
                    };
                    lbl.into()
                } else {
                    ContentBlock::ResourceLink(
                        ResourceLink::new(&*a.name, format!("file://{}", a.path))
                            .mime_type(ne(&a.mime)),
                    )
                };
                SessionUpdate::UserMessageChunk(ch(blk))
            }
            pb::part_info::Kind::ToolCall(t) if !user && !t.call_id.is_empty() => self.tool(t)?,
            _ => return None,
        })
    }
    fn tool(&mut self, t: &pb::ToolCallPart) -> Option<SessionUpdate> {
        let prev = self.2.insert(t.call_id.clone(), t.state);
        if prev == Some(t.state) {
            return None;
        }
        let st = TES::try_from(t.state).unwrap_or_default();
        let status = match st {
            TES::Running => ToolCallStatus::InProgress,
            TES::Ok => ToolCallStatus::Completed,
            TES::Error | TES::Denied => ToolCallStatus::Failed,
            _ => ToolCallStatus::Pending,
        };
        let inp = serde_json::from_slice::<Value>(t.input_json.as_bytes()).ok();
        let out = serde_json::from_slice::<Value>(t.output_json.as_bytes()).ok();
        let raw_p = js(inp.as_ref(), "path");
        let path = raw_p
            .filter(|r| !r.contains("://"))
            .map(|r| norm_path(&self.0.join(r), false));
        let shown = path
            .as_ref()
            .map(|p| p.strip_prefix(&self.0).unwrap_or(p).display().to_string())
            .or_else(|| raw_p.map(str::to_owned));
        let dtitle = match (
            t.tool.as_str(),
            js(inp.as_ref(), "command"),
            js(inp.as_ref(), "pattern"),
        ) {
            ("read", ..) => format!("Read {}", shown.unwrap_or_default()),
            ("write", ..) => format!("Write {}", shown.unwrap_or_default()),
            ("edit", ..) => format!("Edit {}", shown.unwrap_or_default()),
            ("bash", Some(cmd), _) => cmd.into(),
            ("grep", _, Some(pat)) => format!("grep {pat}"),
            ("todo", ..) => "Update plan".into(),
            _ => t.tool.clone(),
        };
        let (locs, diff) = file_details(&t.tool, inp.as_ref(), path);
        let title = js(out.as_ref(), "title").and_then(ne).unwrap_or(dtitle);
        let mut content: Vec<_> = diff.into_iter().collect();
        if content.is_empty() {
            let txt = match st {
                TES::Ok => js(out.as_ref(), "output"),
                TES::Error | TES::Denied => Some(t.error_message.as_str()),
                _ => None,
            };
            if let Some(s) = txt.filter(|s| !s.is_empty()) {
                content.push(ToolCallContent::from(s.to_owned()));
            }
        }
        let mut flds = ToolCallUpdateFields::new()
            .status(status)
            .title(title)
            .kind(tool_kind(&t.tool));
        flds = flds
            .content(content)
            .locations(locs)
            .raw_input(inp)
            .raw_output(out);
        let upd = ToolCallUpdate::new(t.call_id.clone(), flds);
        Some(if prev.is_none() {
            SessionUpdate::ToolCall(ToolCall::try_from(upd).ok()?.name(t.tool.clone()))
        } else {
            SessionUpdate::ToolCallUpdate(upd)
        })
    }
}

fn ask_fields(
    action: Option<&str>,
    resource: Option<&str>,
    tool: &str,
    input: Option<&Value>,
) -> ToolCallUpdateFields {
    let fa = action.filter(|n| matches!(*n, "read" | "edit" | "write" | "grep"));
    let name = fa.unwrap_or(if tool.is_empty() {
        action.unwrap_or_default()
    } else {
        tool
    });
    let (kind, locs, diff) = if action == Some("external_directory") {
        let mut locs = Vec::new();
        if let Some(p) = resource
            .map(|p| match p.strip_suffix("/*") {
                Some("") => "/",
                Some(d) => d,
                None => p,
            })
            .map(Path::new)
            .filter(|p| p.is_absolute())
        {
            locs.push(ToolCallLocation::new(norm_path(p, true)));
        }
        (ToolKind::Other, locs, None)
    } else {
        let ok_p = js(input, "path").is_none_or(|p| !p.contains("://"));
        let path = resource
            .filter(|r| fa.is_some() && ok_p && !r.contains("://"))
            .map(Path::new)
            .filter(|p| p.is_absolute())
            .map(|p| norm_path(p, true));
        let (locs, diff) = file_details(name, input, path);
        (tool_kind(name), locs, diff)
    };
    ToolCallUpdateFields::new()
        .kind(kind)
        .locations(locs)
        .content(diff.into_iter().collect::<Vec<_>>())
        .raw_input(input.cloned())
}
fn norm_path(path: &Path, resolve: bool) -> PathBuf {
    let (mut base, tail) = if resolve {
        path.ancestors()
            .find_map(|a| {
                std::fs::canonicalize(a)
                    .ok()
                    .and_then(|r| path.strip_prefix(a).ok().map(|t| (r, t)))
            })
            .unwrap_or_else(|| (PathBuf::new(), path))
    } else {
        (PathBuf::new(), path)
    };
    for c in tail.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                base.pop();
            }
            other => base.push(other.as_os_str()),
        }
    }
    base
}
fn file_details(
    tool: &str,
    input: Option<&Value>,
    path: Option<PathBuf>,
) -> (Vec<ToolCallLocation>, Option<ToolCallContent>) {
    let Some(path) = path else {
        return (Vec::new(), None);
    };
    let line = input
        .and_then(|i| i["offset"].as_u64())
        .and_then(|l| u32::try_from(l).ok());
    let diff = match tool {
        "write" => js(input, "content").map(|n| Diff::new(path.clone(), n)),
        "edit" => js(input, "new")
            .map(|n| Diff::new(path.clone(), n).old_text(js(input, "old").map(str::to_owned))),
        _ => None,
    };
    (
        vec![ToolCallLocation::new(path).line(line)],
        diff.map(ToolCallContent::Diff),
    )
}
fn plan(items: &[pb::TodoItem]) -> SessionUpdate {
    let mut out = Vec::with_capacity(items.len());
    for i in items {
        let st = match TodoStatus::try_from(i.status) {
            Ok(TodoStatus::InProgress) => PlanEntryStatus::InProgress,
            Ok(TodoStatus::Completed) => PlanEntryStatus::Completed,
            _ => PlanEntryStatus::Pending,
        };
        out.push(PlanEntry::new(&*i.content, PlanEntryPriority::Medium, st));
    }
    SessionUpdate::Plan(Plan::new(out))
}

pub(super) async fn run(
    db: String,
    flags: crate::headless::RunFlags,
    temp: bool,
) -> anyhow::Result<()> {
    let _ =
        crate::app::builtin_selection_for(flags.runtime.bare, flags.runtime.bundles.as_deref())?;
    let model = flags.model.clone();
    let spec = daemon::DaemonSpec {
        db,
        flags,
        allow_hosts: Vec::new(),
        exe: std::env::current_exe()?,
    };
    let url = daemon::start(&spec, daemon::START_WAIT)
        .await?
        .discovery
        .url;
    let boot = Sdk::for_local_daemon(&url, "")?.bootstrap().await?;
    let ver = boot.location.as_ref().map_or("", |l| l.version.as_str());
    anyhow::ensure!(
        semver::Version::parse(ver).is_ok_and(|v| v >= semver::Version::new(0, 54, 0)),
        "ACP requires hya backend 0.54.0 or newer (found {ver}). Run `hya server restart` for this database."
    );
    let agent = Arc::new(Agent {
        backend: Arc::new(Backend {
            spec: Some(spec),
            url: Mutex::new(url),
        }),
        model,
        temp,
        ..Default::default()
    });
    let res = endpoint(&agent).connect_to(Stdio::new()).await;
    agent.shutdown.cancel();
    agent.work.close();
    agent.work.wait().await;
    res?;
    Ok(())
}

fn endpoint(agent: &Arc<Agent>) -> impl ConnectTo<Client> + use<> {
    macro_rules! on {
        ($b:expr, $a:ident, |$r:ident: $ty:ty, $rp:ident, $c:pat_param| $body:expr) => {{
            let $a = agent.clone();
            $b.on_receive_request(
                async move |$r: $ty, $rp, $c| $body,
                agent_client_protocol::on_receive_request!(),
            )
        }};
    }
    macro_rules! open {
        ($b:expr, $r:ident: $ty:ty, $ex:expr, $fk:expr, $re:expr, $mk:expr) => {
            on!($b, a, |$r: $ty, rp, c| a
                .open(&$r.cwd, $r.mcp_servers, $ex, $fk, $re, rp, c, $mk)
                .await)
        };
    }
    let b = agent_client_protocol::Agent.v1().name("hya");
    let b = on!(b, a, |r: InitializeRequest, rp, _| rp
        .respond_with_result(a.initialize(r)));
    let b = open!(b, r: NewSessionRequest, None, false, false, |id, m, o| NewSessionResponse::new(id).modes(m).config_options(o));
    let b = open!(b, r: LoadSessionRequest, Some(&r.session_id.0), false, true, |_, m, o| LoadSessionResponse::new().modes(m).config_options(o));
    let b = open!(b, r: ResumeSessionRequest, Some(&r.session_id.0), false, false, |_, m, o| ResumeSessionResponse::new().modes(m).config_options(o));
    let b = open!(b, r: ForkSessionRequest, Some(&r.session_id.0), true, false, |id, m, o| ForkSessionResponse::new(id).modes(m).config_options(o));
    let b = on!(b, a, |r: ListSessionsRequest, rp, _| rp
        .respond_with_result(a.list(r).await));
    let b = on!(b, a, |r: DeleteSessionRequest, rp, _| {
        let res = async {
            a.ready()?;
            let sdk = a.backend.sdk("").await?;
            let out = sok(&r.session_id.0, sdk.delete_session(&r.session_id.0).await)
                .map(|()| DeleteSessionResponse::new());
            if let Some(s) = lock(&a.sessions).remove(&r.session_id) {
                s.cancel();
            }
            out
        }
        .await;
        rp.respond_with_result(res)
    });
    let b = on!(b, a, |r: SetSessionModeRequest, rp, c| {
        let v = SessionConfigOptionValue::value_id(r.mode_id.0.to_string());
        rp.respond_with_result(
            a.configure(&r.session_id, None, v, &c)
                .await
                .map(|_| SetSessionModeResponse::new()),
        )
    });
    let b = on!(b, a, |r: SetSessionConfigOptionRequest, rp, c| {
        rp.respond_with_result(
            a.configure(&r.session_id, Some(&r.config_id.0), r.value, &c)
                .await
                .map(SetSessionConfigOptionResponse::new),
        )
    });
    let b = on!(b, a, |r: PromptRequest, rp, c| a.prompt(r, rp, c));
    let b = on!(b, a, |r: CloseSessionRequest, rp, _| {
        let res = a.session(&r.session_id).map(|s| {
            lock(&a.sessions).remove(&r.session_id);
            s.cancel();
            CloseSessionResponse::new()
        });
        rp.respond_with_result(res)
    });
    let a = agent.clone();
    b.on_receive_notification(
        async move |r: CancelNotification, _| {
            if let Ok(s) = a.session(&r.session_id) {
                s.cancel();
            }
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use agent_client_protocol::{Channel, TransportFrame};
    use futures::StreamExt;
    use hya_api::v2 as pb;
    use serde_json::{Value, json};
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    #[test]
    fn prompt_turn_handles_commands_images_and_updates_dedupe() {
        let cmds = ["review".to_owned()];
        let Ok(pb::create_turn_request::Kind::Command(c)) = prompt_turn(
            vec![ContentBlock::Text(TextContent::new("/review  src/lib.rs "))],
            &cmds,
        ) else {
            panic!("expected command")
        };
        assert_eq!(
            (c.command.as_str(), c.arguments.as_str()),
            ("review", "src/lib.rs")
        );
        let img = ContentBlock::Image(
            ImageContent::new("aGk=", "image/png").uri("file:///w/shot.png".to_owned()),
        );
        let Ok(pb::create_turn_request::Kind::Prompt(p)) =
            prompt_turn(vec![ContentBlock::Text(TextContent::new("hi")), img], &[])
        else {
            panic!("expected prompt")
        };
        assert_eq!(
            (
                p.attachments[0].name.as_str(),
                p.attachments[0].data.as_slice()
            ),
            ("shot.png", b"hi".as_slice())
        );

        let mut upd = Updates(PathBuf::from("/w"), HashMap::new(), HashMap::new());
        let part = pb::PartInfo {
            id: "p".into(),
            kind: Some(pb::part_info::Kind::ToolCall(pb::ToolCallPart {
                call_id: "c".into(),
                tool: "edit".into(),
                input_json: r#"{"path":"../outside.rs","old":"x","new":"y"}"#.into(),
                state: pb::ToolExecutionState::Running as i32,
                ..Default::default()
            })),
        };
        let msg = pb::MessageInfo {
            id: "m".into(),
            role: pb::Role::Assistant as i32,
            parts: vec![part],
            ..Default::default()
        };
        assert_eq!(upd.message(&msg).len(), 1);
        assert!(upd.message(&msg).is_empty());
        let fields = ask_fields(Some("external_directory"), Some("/*"), "grep", None);
        assert_eq!(
            fields.locations.unwrap(),
            [ToolCallLocation::new(Path::new("/"))]
        );
    }

    #[test]
    fn failed_turns_always_carry_a_message() {
        let wire = |e: Error| serde_json::to_value(e).unwrap();
        let e = wire(failed_turn(String::new(), String::new()));
        assert_eq!(e["code"], -32011);
        assert_eq!(e["message"], "Turn failed without an error message");
        let e = wire(failed_turn("provider_error".into(), "HTTP 400".into()));
        assert_eq!(
            e,
            json!({"code": -32011, "message": "HTTP 400", "data": {"code": "provider_error"}})
        );
    }

    #[tokio::test]
    async fn temp_agent_rejects_fork_and_initializes_v1() {
        let agent = Arc::new(Agent {
            temp: true,
            ..Default::default()
        });
        let (mut editor, adapter) = Channel::duplex();
        let task = tokio::spawn(endpoint(&agent).connect_to(adapter));
        let send = |id: u64, method: &str, params: Value| {
            let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
            editor
                .tx
                .unbounded_send(TransportFrame::Single(serde_json::from_value(msg).unwrap()))
                .unwrap();
        };
        send(
            1,
            "initialize",
            json!({"protocolVersion":1, "clientCapabilities":{}}),
        );
        let Some(TransportFrame::Single(m)) =
            tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                .await
                .unwrap()
        else {
            panic!()
        };
        let v = serde_json::to_value(m).unwrap();
        assert_eq!(v["result"]["protocolVersion"], 1);
        assert!(v["result"]["agentCapabilities"]["sessionCapabilities"]["fork"].is_null());
        send(
            2,
            "session/fork",
            json!({"sessionId":"s","cwd":"/tmp","mcpServers":[]}),
        );
        let Some(TransportFrame::Single(m)) =
            tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(serde_json::to_value(m).unwrap()["error"]["code"], -32601);
        drop(editor);
        let _ = task.await;
    }
}

#[cfg(test)]
mod question_tests;
