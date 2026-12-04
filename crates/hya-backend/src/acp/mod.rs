//! ACP v1 stdio frontend to the local database's backend.
mod admit;
mod ask;
mod config;
mod mcp;
mod prompt;
mod session;
#[cfg(test)]
mod tests;
mod turn;
mod updates;
mod watch;

use crate::daemon;
use agent_client_protocol::{
    Client, ConnectTo, Error, Result, Stdio,
    schema::ProtocolVersion,
    v1::{ConnectionTo, Responder, schema as acp},
};
use session::{Session, unknown_session};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

type Editor = ConnectionTo<Client>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Agent {
    url: String,
    model: Option<String>,
    /// `--temp`: new sessions are temp chats.
    temp: bool,
    /// What the editor declared in `initialize`.
    client: OnceLock<acp::ClientCapabilities>,
    sessions: Mutex<HashMap<acp::SessionId, Arc<Session>>>,
    shutdown: CancellationToken,
    work: TaskTracker,
}

impl Agent {
    fn ready(&self) -> Result<&acp::ClientCapabilities> {
        self.client.get().ok_or_else(Error::invalid_request)
    }
    fn session(&self, id: &acp::SessionId) -> Result<Arc<Session>> {
        self.ready()?;
        lock(&self.sessions)
            .get(id)
            .cloned()
            .ok_or_else(|| unknown_session(&id.0))
    }
    fn initialize(&self, request: acp::InitializeRequest) -> Result<acp::InitializeResponse> {
        self.client
            .set(request.client_capabilities)
            .map_err(|_| Error::invalid_request())?;
        let sessions = acp::SessionCapabilities::new()
            .list(acp::SessionListCapabilities::new())
            .delete(acp::SessionDeleteCapabilities::new())
            .resume(acp::SessionResumeCapabilities::new())
            .close(acp::SessionCloseCapabilities::new())
            // A fork is an ordinary session, so a temp-chat adapter offers none.
            .fork((!self.temp).then(acp::SessionForkCapabilities::new));
        Ok(acp::InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(acp::Implementation::new("hya", hya_version::VERSION))
            .agent_capabilities(
                acp::AgentCapabilities::new()
                    .load_session(true)
                    .prompt_capabilities(
                        acp::PromptCapabilities::new()
                            .image(true)
                            .embedded_context(true),
                    )
                    .mcp_capabilities(acp::McpCapabilities::new().http(true).sse(true))
                    .session_capabilities(sessions),
            ))
    }
    /// Forget the session and cancel its turn. Its MCP peers stop when the
    /// turn task releases the last reference.
    fn close(&self, id: &acp::SessionId) -> Result<acp::CloseSessionResponse> {
        let session = self.session(id)?;
        lock(&self.sessions).remove(id);
        if let Some(token) = lock(&session.active).as_ref() {
            token.cancel();
        }
        Ok(acp::CloseSessionResponse::new())
    }

    fn prompt(
        &self,
        request: acp::PromptRequest,
        responder: Responder<acp::PromptResponse>,
        client: Editor,
    ) -> Result<()> {
        let session = match self.session(&request.session_id) {
            Ok(s) => s,
            Err(e) => return responder.respond_with_error(e),
        };
        if session
            .peers
            .as_ref()
            .is_some_and(|p| p.disconnected.is_cancelled())
        {
            return responder
                .respond_with_error(Error::new(-32011, "Session MCP connection closed"));
        }
        let kind = match prompt::turn(request.prompt, &session.commands) {
            Ok(kind) => kind,
            Err(e) => return responder.respond_with_error(e),
        };
        let wants = self
            .ready()
            .map_or_else(|_| turn::Wants::default(), turn::Wants::of);
        let cancel = self.shutdown.child_token();
        {
            let mut active = lock(&session.active);
            if active.is_some() {
                return responder.respond_with_error(busy());
            }
            *active = Some(cancel.clone());
        }
        self.work.spawn(async move {
            let request_cancel = responder.cancellation();
            let run = turn::run(&session, client, kind, wants, &cancel);
            tokio::pin!(run);
            let result = tokio::select! {
                result = &mut run => result,
                () = request_cancel.cancelled() => {cancel.cancel(); run.await}
            };
            let mut active = lock(&session.active);
            let _ = responder.respond_with_result(result.map(acp::PromptResponse::new));
            active.take();
            session.idle.notify_one();
        });
        Ok(())
    }
}
fn busy() -> Error {
    Error::new(-32010, "Session is busy")
}

fn turn_error(code: String, message: String) -> Error {
    if code == "provider_auth" {
        return Error::auth_required().data(serde_json::json!({"code":code,"message":message,"hint":"Configure the provider or run `hya auth login <provider>` in a terminal."}));
    }
    Error::new(-32011, message).data(serde_json::json!({"code":code}))
}

fn api(error: hya_sdk::SdkError) -> Error {
    match error {
        hya_sdk::SdkError::Api { ref code, .. } if code == "session_busy" => busy(),
        hya_sdk::SdkError::Api { code, message } if code == "invalid_argument" => {
            Error::invalid_params().data(message)
        }
        other => Error::into_internal_error(other),
    }
}

pub(super) async fn run(
    db: String,
    model: Option<String>,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
    temp: bool,
) -> anyhow::Result<()> {
    let _ = crate::app::builtin_selection_for(bare, bundles.as_deref())?;
    let spec = daemon::DaemonSpec {
        db,
        model: model.clone(),
        bare,
        bundles,
        pure,
        yolo: false,
        allow_hosts: Vec::new(),
        exe: std::env::current_exe()?,
    };
    let url = daemon::start(&spec, daemon::START_WAIT)
        .await?
        .discovery
        .url;
    let bootstrap = hya_sdk::Sdk::for_local_daemon(&url, "")?
        .bootstrap()
        .await?;
    let version = bootstrap
        .location
        .as_ref()
        .map(|loc| loc.version.as_str())
        .unwrap_or_default();
    anyhow::ensure!(
        semver::Version::parse(version).is_ok_and(|v| v >= semver::Version::new(0, 54, 0)),
        "ACP requires hya backend 0.54.0 or newer (found {version}). Run `hya server restart` for this database."
    );
    let agent = Arc::new(Agent {
        url,
        model,
        temp,
        ..Default::default()
    });
    let result = endpoint(&agent).connect_to(Stdio::new()).await;
    agent.shutdown.cancel();
    agent.work.close();
    agent.work.wait().await;
    result?;
    Ok(())
}

fn endpoint(agent: &Arc<Agent>) -> impl ConnectTo<Client> + use<> {
    let init = agent.clone();
    let new = agent.clone();
    let load = agent.clone();
    let resume = agent.clone();
    let fork = agent.clone();
    let list = agent.clone();
    let delete = agent.clone();
    let mode = agent.clone();
    let option = agent.clone();
    let prompt = agent.clone();
    let close = agent.clone();
    let cancel = agent.clone();
    agent_client_protocol::Agent
        .v1()
        .name("hya")
        .on_receive_request(
            async move |request: acp::InitializeRequest, responder, _| {
                responder.respond_with_result(init.initialize(request))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::NewSessionRequest, responder, client| {
                let result = async {
                    let wants = turn::Wants::of(new.ready()?);
                    new.open(
                        &request.cwd,
                        request.mcp_servers,
                        None,
                        false,
                        client.clone(),
                        wants,
                    )
                    .await
                }
                .await;
                match result {
                    Ok(opened) => {
                        responder.respond(
                            acp::NewSessionResponse::new(opened.session.id.clone())
                                .modes(opened.modes.clone())
                                .config_options(opened.options.clone()),
                        )?;
                        opened.announce(&new, &client)
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::LoadSessionRequest, responder, client| {
                let result = async {
                    let wants = turn::Wants::of(load.ready()?);
                    load.open(
                        &request.cwd,
                        request.mcp_servers,
                        Some(&request.session_id.0),
                        true,
                        client.clone(),
                        wants,
                    )
                    .await
                }
                .await;
                let mut opened = match result {
                    Ok(opened) => opened,
                    Err(error) => return responder.respond_with_error(error),
                };
                for update in opened.replay.drain(..) {
                    client.send_notification(acp::SessionNotification::new(
                        opened.session.id.clone(),
                        update,
                    ))?;
                }
                responder.respond(
                    acp::LoadSessionResponse::new()
                        .modes(opened.modes.clone())
                        .config_options(opened.options.clone()),
                )?;
                opened.announce(&load, &client)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::ResumeSessionRequest, responder, client| {
                let result = async {
                    let wants = turn::Wants::of(resume.ready()?);
                    resume
                        .open(
                            &request.cwd,
                            request.mcp_servers,
                            Some(&request.session_id.0),
                            false,
                            client.clone(),
                            wants,
                        )
                        .await
                }
                .await;
                match result {
                    Ok(opened) => {
                        responder.respond(
                            acp::ResumeSessionResponse::new()
                                .modes(opened.modes.clone())
                                .config_options(opened.options.clone()),
                        )?;
                        opened.announce(&resume, &client)
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::ForkSessionRequest, responder, client| {
                let result = async {
                    let wants = turn::Wants::of(fork.ready()?);
                    fork.fork(request, client.clone(), wants).await
                }
                .await;
                match result {
                    Ok(opened) => {
                        responder.respond(
                            acp::ForkSessionResponse::new(opened.session.id.clone())
                                .modes(opened.modes.clone())
                                .config_options(opened.options.clone()),
                        )?;
                        opened.announce(&fork, &client)
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::ListSessionsRequest, responder, _| {
                responder.respond_with_result(list.list(request).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::DeleteSessionRequest, responder, _| {
                responder.respond_with_result(delete.delete(&request.session_id).await)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::SetSessionModeRequest, responder, client| {
                let value = acp::SessionConfigOptionValue::value_id(request.mode_id.0.to_string());
                let result = mode
                    .configure(&request.session_id, None, value, &client)
                    .await
                    .map(|_| acp::SetSessionModeResponse::new());
                responder.respond_with_result(result)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::SetSessionConfigOptionRequest, responder, client| {
                let result = option
                    .configure(
                        &request.session_id,
                        Some(&request.config_id.0),
                        request.value,
                        &client,
                    )
                    .await
                    .map(acp::SetSessionConfigOptionResponse::new);
                responder.respond_with_result(result)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::PromptRequest, responder, client| {
                prompt.prompt(request, responder, client)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::CloseSessionRequest, responder, _| {
                responder.respond_with_result(close.close(&request.session_id))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |request: acp::CancelNotification, _| {
                if let Ok(session) = cancel.session(&request.session_id)
                    && let Some(token) = lock(&session.active).as_ref()
                {
                    token.cancel()
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
}
