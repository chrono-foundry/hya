//! Session lifecycle: open a new or existing hya session for the editor,
//! replay a loaded one, list, delete, and change its mode and options.
use agent_client_protocol::{Error, Result, v1::schema as acp};
use hya_api::sdk::Sdk;
use hya_api::v2 as pb;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64},
    },
};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    Agent, Editor, api,
    config::{Config, EFFORT},
    lock, mcp,
    turn::Wants,
    updates, watch,
};

pub(super) struct Session {
    pub(super) sdk: Arc<Sdk>,
    pub(super) id: String,
    /// The session's own workdir, against which tool paths resolve.
    pub(super) workdir: PathBuf,
    pub(super) active: Mutex<Option<CancellationToken>>,
    pub(super) idle: Arc<Notify>,
    pub(super) seen_seq: AtomicU64,
    pub(super) stopping_notified: AtomicBool,
    pub(super) peers: Option<mcp::Peers>,
    pub(super) config: Mutex<Config>,
    /// Slash command names its command turns expand.
    pub(super) commands: Vec<String>,
    /// Stops the task that follows session changes and keeps the daemon's watch alive.
    _watch: DropGuard,
}

/// What a setup request answers besides the session id.
pub(super) struct Opened {
    pub(super) session: Arc<Session>,
    pub(super) modes: acp::SessionModeState,
    pub(super) options: Vec<acp::SessionConfigOption>,
    pub(super) replay: Vec<acp::SessionUpdate>,
    commands: Vec<acp::AvailableCommand>,
    ready: oneshot::Sender<()>,
}

impl Opened {
    /// Tell the editor the session's commands, once it knows the session.
    pub(super) fn announce(self, agent: &Agent, client: &Editor) -> Result<()> {
        client.send_notification(acp::SessionNotification::new(
            self.session.id.clone(),
            acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(
                self.commands,
            )),
        ))?;
        // Reopening replaces the earlier handle and cancels its prompt.
        let id = acp::SessionId::new(self.session.id.clone());
        if let Some(earlier) = lock(&agent.sessions).insert(id, self.session)
            && let Some(turn) = lock(&earlier.active).as_ref()
        {
            turn.cancel();
        }
        let _ = self.ready.send(());
        Ok(())
    }
}

/// Codes the backend answers for a session id that names no session
/// (`invalid_argument`: not even a session id).
pub(super) fn missing(code: &str) -> bool {
    matches!(code, "session_not_found" | "invalid_argument")
}

pub(super) fn unknown_session(id: &str) -> Error {
    Error::new(-32002, "Unknown session").data(serde_json::json!({ "sessionId": id }))
}

/// Validate the workspace before creating a session or starting MCP peers.
async fn workspace(cwd: &Path) -> Result<PathBuf> {
    let invalid =
        || Error::invalid_params().data("cwd must be an existing absolute directory".to_owned());
    if !cwd.is_absolute() {
        return Err(invalid());
    }
    let canonical = tokio::fs::canonicalize(cwd).await.map_err(|_| invalid())?;
    if !tokio::fs::metadata(&canonical)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return Err(invalid());
    }
    crate::permissions_cmd::preflight(&canonical, None)
        .map_err(|error| Error::invalid_params().data(error.to_string()))?;
    Ok(canonical)
}

impl Agent {
    /// Open `existing`, or a new session, in the validated workspace.
    pub(super) async fn open(
        &self,
        cwd: &Path,
        servers: Vec<acp::McpServer>,
        existing: Option<&str>,
        replay: bool,
        client: Editor,
        wants: Wants,
    ) -> Result<Opened> {
        let canonical = workspace(cwd).await?;
        let dir = canonical.to_str().ok_or_else(Error::invalid_params)?;
        let sdk =
            Arc::new(Sdk::for_local_daemon(&self.url, dir).map_err(Error::into_internal_error)?);
        let id = if let Some(id) = existing {
            id.to_owned()
        } else {
            // Ephemeral: a session the editor closes without prompting (an
            // orchestrator's model probe, say) leaves nothing behind.
            let request = pb::CreateSessionRequest {
                workdir: Some(dir.into()),
                model: self.model.clone().unwrap_or_default(),
                ephemeral: true,
                temp_chat: self.temp,
                ..Default::default()
            };
            sdk.create_session(request).await.map_err(api)?.id
        };
        let replace = existing.is_some();
        let opened = self
            .attach(
                &sdk, &id, &canonical, servers, replace, replay, client, wants,
            )
            .await;
        if opened.is_err() && !replace {
            let _ = sdk.delete_session(&id).await;
        }
        opened
    }

    #[allow(clippy::too_many_arguments)]
    async fn attach(
        &self,
        sdk: &Arc<Sdk>,
        id: &str,
        cwd: &Path,
        servers: Vec<acp::McpServer>,
        replace: bool,
        replay: bool,
        client: Editor,
        wants: Wants,
    ) -> Result<Opened> {
        let info = match sdk.get_session(id).await {
            Err(hya_api::sdk::SdkError::Api { code, .. }) if missing(&code) => {
                return Err(unknown_session(id));
            }
            other => other.map_err(api)?,
        };
        // Attach before MCP discovery, which may outlast the unused-session grace period.
        let stream = sdk.stream_session(id, info.last_seq).await.map_err(api)?;
        let config = Config::read(sdk, &info).await?;
        let commands = commands(sdk, id).await?;
        let (modes, options) = (config.modes(), config.options());
        let workdir = PathBuf::from(info.workdir);
        let replay = if replay {
            collect_replay(sdk, id, &workdir).await?
        } else {
            Vec::new()
        };
        // All fallible reads precede the lease replacement.
        let has_peers = !servers.is_empty();
        let peers = if replace || has_peers {
            let (_, lease) = mcp::Peers::open(
                &self.url,
                cwd,
                self.model.clone().unwrap_or_default(),
                servers,
                Some(id),
                self.temp,
            )
            .await
            .map_err(|e| Error::invalid_params().data(e.to_string()))?;
            // An empty lease has already cleared the old exports.
            has_peers.then_some(lease)
        } else {
            None
        };
        let stop = self.shutdown.child_token();
        let session = Arc::new(Session {
            workdir,
            sdk: sdk.clone(),
            id: id.to_owned(),
            active: Mutex::default(),
            idle: Arc::default(),
            seen_seq: AtomicU64::new(info.last_seq),
            stopping_notified: AtomicBool::default(),
            peers,
            commands: commands.iter().map(|c| c.name.clone()).collect(),
            config: Mutex::new(config),
            _watch: stop.clone().drop_guard(),
        });
        let (ready, gate) = oneshot::channel();
        self.work.spawn(watch::run(
            Arc::downgrade(&session),
            stream,
            client,
            wants,
            stop,
            gate,
        ));
        Ok(Opened {
            session,
            modes,
            options,
            replay,
            commands,
            ready,
        })
    }

    /// Fork a session at its head and open the fork for the editor.
    pub(super) async fn fork(
        &self,
        request: acp::ForkSessionRequest,
        client: Editor,
        wants: Wants,
    ) -> Result<Opened> {
        if self.temp {
            return Err(Error::method_not_found());
        }
        let cwd = workspace(&request.cwd).await?;
        let dir = cwd.to_str().ok_or_else(Error::invalid_params)?;
        let sdk =
            Arc::new(Sdk::for_local_daemon(&self.url, dir).map_err(Error::into_internal_error)?);
        let forked = match sdk.fork_session(&request.session_id.0).await {
            Err(hya_api::sdk::SdkError::Api { code, .. }) if missing(&code) => {
                return Err(unknown_session(&request.session_id.0));
            }
            other => other.map_err(api)?,
        };
        let opened = self
            .attach(
                &sdk,
                &forked.id,
                &cwd,
                request.mcp_servers,
                true,
                false,
                client,
                wants,
            )
            .await;
        if opened.is_err() {
            let _ = sdk.delete_session(&forked.id).await;
        }
        opened
    }

    pub(super) async fn list(
        &self,
        request: acp::ListSessionsRequest,
    ) -> Result<acp::ListSessionsResponse> {
        self.ready()?;
        let sdk = Sdk::for_local_daemon(&self.url, "").map_err(Error::into_internal_error)?;
        let page = pb::PageRequest {
            cursor: request.cursor.unwrap_or_default(),
            limit: 100,
        };
        let cwd = match request.cwd {
            Some(cwd) => Some(tokio::fs::canonicalize(&cwd).await.unwrap_or(cwd)),
            None => None,
        };
        // Sessions of the cwd's Project; an unknown directory has none.
        let response = match &cwd {
            Some(cwd) => match sdk
                .resolve_project(&cwd.to_string_lossy())
                .await
                .map_err(api)?
            {
                Some(project) => sdk.list_project_sessions(&project.id, Some(page)).await,
                None => return Ok(acp::ListSessionsResponse::new(Vec::new())),
            },
            None => sdk.list_sessions(Some(page)).await,
        }
        .map_err(api)?;
        let sessions = response
            .sessions
            .into_iter()
            // An ephemeral session is one nobody has used yet: nothing to resume.
            .filter(|s| {
                s.parent.is_empty()
                    && !s.ephemeral
                    && !s.temp_chat
                    && cwd.as_ref().is_none_or(|cwd| Path::new(&s.workdir) == cwd)
            })
            .map(|s| {
                acp::SessionInfo::new(s.id, s.workdir)
                    .title((!s.title.is_empty()).then_some(s.title))
                    .updated_at(rfc3339(s.time_updated))
            })
            .collect();
        Ok(acp::ListSessionsResponse::new(sessions).next_cursor(
            response
                .page
                .filter(|page| page.has_more)
                .map(|page| page.next_cursor),
        ))
    }

    pub(super) async fn delete(&self, id: &acp::SessionId) -> Result<acp::DeleteSessionResponse> {
        self.ready()?;
        let sdk = Sdk::for_local_daemon(&self.url, "").map_err(Error::into_internal_error)?;
        let result = match sdk.delete_session(&id.0).await {
            Ok(()) => Ok(acp::DeleteSessionResponse::new()),
            Err(hya_api::sdk::SdkError::Api { code, .. }) if missing(&code) => {
                Err(unknown_session(&id.0))
            }
            Err(error) => return Err(api(error)),
        };
        if let Some(session) = lock(&self.sessions).remove(id)
            && let Some(turn) = lock(&session.active).as_ref()
        {
            turn.cancel();
        }
        result
    }

    /// Set config option `option` (`None`: the mode) and tell the editor
    /// about every option the change moved.
    pub(super) async fn configure(
        &self,
        id: &acp::SessionId,
        option: Option<&str>,
        value: acp::SessionConfigOptionValue,
        client: &Editor,
    ) -> Result<Vec<acp::SessionConfigOption>> {
        let session = self.session(id)?;
        let refreshed = if option == Some(EFFORT) {
            Some(session.sdk.get_session(&session.id).await.map_err(api)?)
        } else {
            None
        };
        let request = {
            let mut config = lock(&session.config);
            if let Some(info) = &refreshed
                && info.last_seq >= session.watermark()
            {
                config.follow(info);
            }
            config.update(&session.id, option.unwrap_or("mode"), &value)?
        };
        let info = session.sdk.update_session(request).await.map_err(api)?;
        let mut config = lock(&session.config);
        let mode = config.mode().to_owned();
        if info.last_seq >= session.watermark() {
            config.follow(&info);
        }
        let options = config.options();
        if config.mode() != mode && option.is_some() {
            client.send_notification(acp::SessionNotification::new(
                session.id.clone(),
                acp::SessionUpdate::CurrentModeUpdate(acp::CurrentModeUpdate::new(
                    config.mode().to_owned(),
                )),
            ))?;
        }
        if option.is_none() {
            client.send_notification(acp::SessionNotification::new(
                session.id.clone(),
                acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(
                    options.clone(),
                )),
            ))?;
        }
        Ok(options)
    }
}

/// Protojson renders a timestamp as RFC 3339, the form ACP expects.
fn rfc3339(time: Option<impl serde::Serialize>) -> Option<String> {
    match serde_json::to_value(time?) {
        Ok(serde_json::Value::String(time)) => Some(time),
        _ => None,
    }
}

/// The session's slash commands, as the editor offers them.
async fn commands(sdk: &Sdk, session: &str) -> Result<Vec<acp::AvailableCommand>> {
    let mut commands = Vec::new();
    let mut page = pb::PageRequest {
        cursor: String::new(),
        limit: 500,
    };
    loop {
        let response = sdk
            .list_session_commands(session, &page)
            .await
            .map_err(api)?;
        commands.extend(response.commands.into_iter().map(|command| {
            let input = (!command.argument_hint.is_empty()).then(|| {
                acp::AvailableCommandInput::Unstructured(acp::UnstructuredCommandInput::new(
                    command.argument_hint,
                ))
            });
            acp::AvailableCommand::new(command.name, command.description).input(input)
        }));
        match response.page {
            Some(next) if next.has_more => page.cursor = next.next_cursor,
            _ => break,
        }
    }
    Ok(commands)
}

/// Read the full transcript and plan before replacing the editor's MCP lease.
async fn collect_replay(sdk: &Sdk, id: &str, workdir: &Path) -> Result<Vec<acp::SessionUpdate>> {
    let mut updates = updates::Updates::new(workdir.to_path_buf());
    let mut replay = Vec::new();
    let mut page = pb::PageRequest {
        cursor: String::new(),
        limit: 500,
    };
    loop {
        let response = sdk.list_messages_page(id, &page).await.map_err(api)?;
        for message in &response.messages {
            replay.extend(updates.message(message));
        }
        match response.page {
            Some(next) if next.has_more => page.cursor = next.next_cursor,
            _ => break,
        }
    }
    let todo = sdk.todo(id).await.map_err(api)?;
    if !todo.items.is_empty() {
        replay.push(updates::plan(&todo.items));
    }
    Ok(replay)
}
