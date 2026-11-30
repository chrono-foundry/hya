//! Session lifecycle: open a new or existing hya session for the editor,
//! replay a loaded one, list, delete, and change its mode and options.
use agent_client_protocol::{Error, Result, v1::schema as acp};
use futures::StreamExt;
use hya_api::v2 as pb;
use hya_sdk::Sdk;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{Agent, Editor, api, config::Config, lock, mcp, updates};

pub(super) struct Session {
    pub(super) sdk: Sdk,
    pub(super) id: String,
    /// The session's own workdir, against which tool paths resolve.
    pub(super) workdir: PathBuf,
    pub(super) active: Mutex<Option<CancellationToken>>,
    pub(super) peers: Option<mcp::Peers>,
    pub(super) config: Mutex<Config>,
    /// Slash command names its command turns expand.
    pub(super) commands: Vec<String>,
    /// Stops the watch that keeps a new, still unused session from being
    /// dropped while the editor holds it.
    _watch: DropGuard,
}

/// What a setup request answers besides the session id.
pub(super) struct Opened {
    pub(super) session: Arc<Session>,
    pub(super) modes: acp::SessionModeState,
    pub(super) options: Vec<acp::SessionConfigOption>,
    commands: Vec<acp::AvailableCommand>,
}

impl Opened {
    /// Tell the editor the session's commands, once it knows the session.
    pub(super) fn announce(self, client: &Editor) -> Result<()> {
        client.send_notification(acp::SessionNotification::new(
            self.session.id.clone(),
            acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(
                self.commands,
            )),
        ))
    }
}

/// Codes the backend answers for a session id that names no session
/// (`invalid_argument`: not even a session id).
fn missing(code: &str) -> bool {
    matches!(code, "session_not_found" | "invalid_argument")
}

pub(super) fn unknown_session(id: &str) -> Error {
    Error::new(-32002, "Unknown session").data(serde_json::json!({ "sessionId": id }))
}

impl Agent {
    /// Open `existing`, or a new session, in `cwd` with the editor's MCP servers.
    pub(super) async fn open(
        &self,
        cwd: &Path,
        servers: Vec<acp::McpServer>,
        existing: Option<&str>,
    ) -> Result<Opened> {
        self.ready()?;
        if !cwd.is_absolute() || !tokio::fs::metadata(cwd).await.is_ok_and(|m| m.is_dir()) {
            return Err(Error::invalid_params()
                .data("cwd must be an existing absolute directory".to_owned()));
        }
        let dir = cwd.to_str().ok_or_else(Error::invalid_params)?;
        if std::env::current_dir().is_ok_and(|current| current != cwd) {
            crate::permissions_cmd::preflight(cwd, None)
                .map_err(|error| Error::invalid_params().data(error.to_string()))?;
        }
        let sdk = Sdk::for_local_daemon(&self.url, dir).map_err(Error::into_internal_error)?;
        if let Some(id) = existing {
            match sdk.get_session(id).await {
                Err(hya_sdk::SdkError::Api { code, .. }) if missing(&code) => {
                    return Err(unknown_session(id));
                }
                other => drop(other.map_err(api)?),
            }
        }
        let model = self.model.clone().unwrap_or_default();
        let (id, peers) = if !servers.is_empty() {
            let (id, peers) = mcp::Peers::open(&self.url, cwd, model, servers, existing, self.temp)
                .await
                .map_err(|e| Error::invalid_params().data(e.to_string()))?;
            (id, Some(peers))
        } else if let Some(id) = existing {
            (id.to_owned(), None)
        } else {
            // Ephemeral: a session the editor closes without prompting (an
            // orchestrator's model probe, say) leaves nothing behind.
            let request = pb::CreateSessionRequest {
                workdir: Some(dir.into()),
                model,
                ephemeral: true,
                temp_chat: self.temp,
                ..Default::default()
            };
            (sdk.create_session(request).await.map_err(api)?.id, None)
        };
        let info = sdk.get_session(&id).await.map_err(api)?;
        // The server keeps an unused ephemeral session only while a stream watches it.
        let watch = sdk.stream_session(&id, info.last_seq).await.map_err(api)?;
        let stop = CancellationToken::new();
        tokio::spawn({
            let stop = stop.clone();
            async move {
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = watch.for_each(|_| std::future::ready(())) => {}
                }
            }
        });
        let watch = stop.drop_guard();
        let config = Config::read(&sdk, &info).await?;
        let commands = commands(&sdk, &id).await?;
        let session = Arc::new(Session {
            workdir: PathBuf::from(&info.workdir),
            sdk,
            id: id.clone(),
            active: Mutex::default(),
            peers,
            commands: commands.iter().map(|c| c.name.clone()).collect(),
            config: Mutex::new(config),
            _watch: watch,
        });
        // Opening a session again replaces the editor's earlier handle on it.
        if let Some(earlier) = lock(&self.sessions).insert(acp::SessionId::new(id), session.clone())
            && let Some(turn) = lock(&earlier.active).as_ref()
        {
            turn.cancel();
        }
        let config = lock(&session.config);
        let (modes, options) = (config.modes(), config.options());
        drop(config);
        Ok(Opened {
            session,
            modes,
            options,
            commands,
        })
    }

    /// Replay the session's transcript and plan to the editor.
    pub(super) async fn replay(&self, session: &Session, client: &Editor) -> Result<()> {
        let send = |update| {
            client.send_notification(acp::SessionNotification::new(session.id.clone(), update))
        };
        let mut updates = updates::Updates::new(session.workdir.clone());
        let mut page = pb::PageRequest {
            cursor: String::new(),
            limit: 500,
        };
        loop {
            let response = session
                .sdk
                .list_messages_page(&session.id, &page)
                .await
                .map_err(api)?;
            for message in &response.messages {
                updates.message(message).into_iter().try_for_each(send)?;
            }
            match response.page {
                Some(next) if next.has_more => page.cursor = next.next_cursor,
                _ => break,
            }
        }
        let todo = session.sdk.todo(&session.id).await.map_err(api)?;
        if !todo.items.is_empty() {
            send(updates::plan(&todo.items))?;
        }
        Ok(())
    }

    /// Fork a session at its head and open the fork for the editor.
    pub(super) async fn fork(&self, request: acp::ForkSessionRequest) -> Result<Opened> {
        self.ready()?;
        let sdk = Sdk::for_local_daemon(&self.url, "").map_err(Error::into_internal_error)?;
        let forked = match sdk.fork_session(&request.session_id.0).await {
            Err(hya_sdk::SdkError::Api { code, .. }) if missing(&code) => {
                return Err(unknown_session(&request.session_id.0));
            }
            other => other.map_err(api)?,
        };
        self.open(&request.cwd, request.mcp_servers, Some(&forked.id))
            .await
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
        if let Some(session) = lock(&self.sessions).remove(id)
            && let Some(turn) = lock(&session.active).as_ref()
        {
            turn.cancel();
        }
        let sdk = Sdk::for_local_daemon(&self.url, "").map_err(Error::into_internal_error)?;
        match sdk.delete_session(&id.0).await {
            Err(hya_sdk::SdkError::Api { code, .. }) if missing(&code) => {
                Err(unknown_session(&id.0))
            }
            other => other
                .map_err(api)
                .map(|()| acp::DeleteSessionResponse::new()),
        }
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
        let request =
            lock(&session.config).update(&session.id, option.unwrap_or("mode"), &value)?;
        let info = session.sdk.update_session(request).await.map_err(api)?;
        let mut config = lock(&session.config);
        let mode = config.mode().to_owned();
        config.follow(&info);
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
