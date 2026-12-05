//! `/v2` turn domain: the unified event-driven admission surface and turn
//! control.
//!
//! `CreateTurn` prepares the turn, reserves the session, and hands both to a
//! spawned task that claims the session's turn, admits the prompt under the
//! claim and runs the turn; the call returns once the prompt is admitted and
//! progress arrives through the event streams.
//! `WaitTurn` exists for synchronous clients only.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::routing::{get, post};

use super::Json;

use crate::engine::attachments::PromptAttachment;
use crate::server::ServerState;
use crate::server::runs::{CompletionResult, RunGuard, TurnCompletion};
use crate::tool::host_runtime::TurnStart;
use hya_api::v2 as pb;
use hya_api::v2::create_turn_request::Kind;
use hya_native_v3_wire::domain::{FinishReason, MessageId, ModelRef, SessionId};

use super::V2Error;
use super::session::parse_session;

/// Turn inputs prepared before the run is reserved: everything slow or
/// fallible a turn needs runs before anything is admitted, so a failure
/// admits nothing and a stop never waits on it.
struct PreparedTurn {
    agent: crate::engine::AgentSpec,
    guidance: Option<Arc<str>>,
    external_dirs: Vec<PathBuf>,
    explicit_model: Option<ModelRef>,
}

async fn prepare_turn(
    st: &ServerState,
    session: SessionId,
    explicit_model: Option<ModelRef>,
) -> Result<PreparedTurn, V2Error> {
    let agent =
        crate::server::support::session_turn::session_agent(st, session, explicit_model.as_ref())
            .await?;
    Ok(PreparedTurn {
        agent,
        guidance: None,
        external_dirs: Vec::new(),
        explicit_model,
    })
}

/// What a reserved run's turn task commits before it runs the turn.
enum Admission {
    /// A client prompt, under the id the response already names.
    Prompt {
        message: MessageId,
        text: String,
        attachments: Vec<PromptAttachment>,
    },
    /// A slash command to expand against the runtime admitted for the turn.
    Command {
        message: MessageId,
        command: String,
        arguments: String,
        text: String,
    },
    /// The session's pending restart restore, if it still applies.
    Restore,
}

/// A run reserved before the server began to stop admits nothing.
fn refuse_if_stopping(st: &ServerState) -> Result<(), V2Error> {
    if st.runs.draining() {
        return Err(V2Error::unavailable("the server is stopping"));
    }
    Ok(())
}

/// Commit the run's prompt under the session's turn claim: the client prompt
/// or command (bringing an archived session back and lifting a user stop
/// first), or the restore prompt. `None`: no restore applies any more.
async fn admit(
    st: &ServerState,
    session: SessionId,
    admission: Admission,
    turn: &PreparedTurn,
) -> Result<Option<MessageId>, V2Error> {
    refuse_if_stopping(st)?;
    ensure_session(st, session).await?;
    let message = match admission {
        Admission::Restore => return Ok(st.engine.inject_restart_prompt(session).await?),
        Admission::Prompt {
            message,
            text,
            attachments,
        } => {
            if !attachments.is_empty() {
                ensure_image_input(st, session, &turn.agent).await?;
            }
            super::session::unarchive_for_turn(st, session).await?;
            st.engine
                .admit_user_prompt_with_attachments(session, message, text, attachments)
                .await?
        }
        Admission::Command {
            message,
            command,
            arguments,
            text,
        } => {
            let text = if text.is_empty() {
                let binding = st
                    .engine
                    .active_turn_binding(session)
                    .ok_or_else(|| V2Error::internal("command turn has no admitted binding"))?;
                let place =
                    crate::server::support::catalog_place::CatalogPlace::from_binding(st, binding);
                crate::server::support::command_catalog::expand_session_prompt(
                    st, session, &place, &command, &arguments,
                )
                .await?
                .unwrap_or_else(|| {
                    if arguments.trim().is_empty() {
                        format!("/{command}")
                    } else {
                        format!("/{command} {arguments}")
                    }
                })
            } else {
                text
            };
            super::session::unarchive_for_turn(st, session).await?;
            if let Some(model) = &turn.explicit_model {
                st.engine.switch_model(session, model.clone()).await?;
            }
            st.engine
                .admit_command_prompt_with_id(session, message, command, arguments, text)
                .await?
        }
    };
    Ok(Some(message))
}

/// Hand a reserved run to its turn task and wait until the task admitted its
/// prompt. The task owns everything from admission to the turn's closing
/// assistant pair, and holds `run` until the turn ends (clients see the
/// session busy for exactly that time; a stop waits for it), so dropping the
/// caller strands nothing. `false`: a restore found nothing to restore.
async fn spawn_turn_run(
    st: &ServerState,
    session: SessionId,
    run: RunGuard,
    turn: PreparedTurn,
    admission: Admission,
) -> Result<bool, V2Error> {
    #[cfg(test)]
    if let Some((paused, barrier)) = &st.turn_spawn_barrier
        && *paused == session
    {
        barrier.wait().await;
        barrier.wait().await;
    }
    let (admitted, admission_result) = tokio::sync::oneshot::channel();
    let st = st.clone();
    tokio::spawn(async move {
        if run.admission_closed() {
            drop(run);
            let _ = admitted.send(Err(V2Error::unavailable(
                "the session run was cancelled before admission",
            )));
            return;
        }
        // A client turn takes its step slot before admitting anything, so a
        // full step pool and queue refuse it with `overloaded`.
        let step = match &admission {
            Admission::Restore => None,
            Admission::Prompt { .. } | Admission::Command { .. } => {
                match st.engine.reserve_turn_step(session).await {
                    Ok(step) => Some(step),
                    Err(error) => {
                        drop(run);
                        let _ = admitted.send(Err(error.into()));
                        return;
                    }
                }
            }
        };
        // A busy session (a resident wake's turn included) refuses the run:
        // the server has no prompt queue.
        let claimed = st
            .engine
            .admit_turn(
                session,
                TurnStart::IfIdle,
                &run.token(),
                admit(&st, session, admission, &turn),
            )
            .await;
        let admitted_turn = match (claimed, step) {
            (Ok(Some(admitted_turn)), Some(step)) => admitted_turn.with_step(step),
            (Ok(Some(admitted_turn)), None) => admitted_turn,
            (result, _) => {
                drop(run);
                #[cfg(test)]
                if let Some(hook) = &st.admission_reply_hook {
                    hook();
                }
                let _ = admitted.send(result.map(|_| false));
                return;
            }
        };
        let prompt = admitted_turn.prompt();
        let completion = run.admitted(prompt);
        let outcomes = st.engine.watch_turn_outcomes(session);
        let _ = admitted.send(Ok(true));
        let result = st
            .engine
            .run_admitted_turn(
                admitted_turn,
                &turn.agent,
                run.token(),
                &turn.external_dirs,
                turn.guidance,
                turn.explicit_model,
            )
            .await;
        if let Err(error) = &result {
            tracing::error!(%session, %error, "server turn failed");
        }
        complete_prompt_turn(&st, session, prompt, run, completion, outcomes, result).await;
    });
    admission_result
        .await
        .map_err(|_| V2Error::internal("the turn task ended before admitting its prompt"))?
}

async fn complete_prompt_turn(
    st: &ServerState,
    session: SessionId,
    prompt: MessageId,
    run: RunGuard,
    completion: TurnCompletion,
    outcomes: crate::engine::TurnOutcomeWatch,
    result: Result<FinishReason, crate::core_kernel::CoreError>,
) {
    drop(run);
    let settle = async {
        loop {
            if st.engine.has_active_service_work(session) {
                st.engine.wait_service_work_idle(session).await?;
                tokio::task::consume_budget().await;
            }
            let (epoch, outcome) = outcomes.wait_settled(&result).await;
            // A service can acquire an engine lease before clearing its busy flag.
            if !st.engine.has_active_service_work(session) && outcomes.still_settled(epoch) {
                return Ok(outcome);
            }
        }
    };
    let outcome: Result<_, crate::core_kernel::CoreError> = tokio::select! {
        biased;
        () = completion.deleted() => return,
        result = settle => result,
    };
    let turn = prompt.to_string();
    let info = match outcome {
        Ok(outcome) => finished_turn(
            session,
            &turn,
            outcome.finish,
            outcome.error_code,
            outcome.error_message,
        ),
        Err(error) => failed_turn(session, &turn, &V2Error::from(error)),
    };
    completion.publish(info);
}

impl crate::server::AppState {
    /// Restore interrupted roots through the ordinary server turn context and
    /// run registry. A failed session is logged and does not block startup.
    pub async fn resume_interrupted_turns(&self) -> Vec<SessionId> {
        let st = self.server_state();
        let rows = match st.engine.store().list_pending_resumes().await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::error!(%error, "cannot list pending restores");
                return Vec::new();
            }
        };
        let mut resumed = Vec::new();
        for row in rows {
            let session = row.session;
            match resume_turn(&st, session).await {
                Ok(true) => resumed.push(session),
                Ok(false) => {}
                Err(error) => {
                    tracing::error!(%session, error = %error.message, "cannot restore interrupted turn")
                }
            }
        }
        resumed
    }
}

async fn resume_turn(st: &ServerState, session: SessionId) -> Result<bool, V2Error> {
    if st.is_busy(session) {
        return Err(V2Error::session_busy());
    }
    let turn = prepare_turn(st, session, None).await?;
    let run = st.start_run(session).ok_or_else(V2Error::session_busy)?;
    spawn_turn_run(st, session, run, turn, Admission::Restore).await
}

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        // Prompt attachments ride in the body (base64 in JSON): lift the
        // default 2 MB extractor limit for this route only.
        .route(
            "/v2/sessions/{id}/turns",
            post(create_turn).layer(DefaultBodyLimit::max(crate::server::MAX_TURN_REQUEST_BYTES)),
        )
        .route("/v2/sessions/{id}/turns/{turn}", get(get_turn))
        .route("/v2/sessions/{id}/turns/{turn}/wait", post(wait_turn))
        .route("/v2/sessions/{id}/turns/{turn}/cancel", post(cancel_turn))
}

async fn ensure_session(st: &ServerState, session: SessionId) -> Result<(), V2Error> {
    if st.engine.session_exists(session).await? {
        Ok(())
    } else {
        Err(V2Error::session_not_found(&session.to_string()))
    }
}

/// Current [`pb::TurnInfo`] derived from the run registry and projection.
///
/// The engine admits the user message immediately (finished on admission)
/// and drives the assistant message on the spawned run. Historical results
/// use the requested prompt's own span of the durable transcript.
pub(crate) fn turn_info(
    st: &ServerState,
    session: SessionId,
    turn: &str,
    projection: &hya_native_v3_wire::domain::Projection,
) -> pb::TurnInfo {
    projected_turn_info(st, session, turn, projection, st.is_busy(session))
}

fn projected_turn_info(
    st: &ServerState,
    session: SessionId,
    turn: &str,
    projection: &hya_native_v3_wire::domain::Projection,
    busy: bool,
) -> pb::TurnInfo {
    use hya_native_v3_wire::domain::Role;
    let turn_id = turn.parse::<MessageId>().ok();
    let messages = &projection.session.messages;
    let start = turn_id.and_then(|id| messages.iter().position(|message| message.id == id));
    let (assistant, admitted, has_later_prompt) = match start {
        Some(index) if messages[index].role == Role::User => {
            let following = &messages[index + 1..];
            let end = following
                .iter()
                .position(|message| message.role == Role::User);
            let mut assistants = following[..end.unwrap_or(following.len())]
                .iter()
                .rev()
                .filter(|message| message.role == Role::Assistant);
            let answer = assistants
                .clone()
                .find(|message| message.finish.is_some())
                .or_else(|| assistants.next());
            (answer, messages[index].finish, end.is_some())
        }
        Some(index) if messages[index].role == Role::Assistant => {
            (Some(&messages[index]), None, index + 1 < messages.len())
        }
        _ => (None, None, false),
    };
    if busy && (st.runs.admitted_turn(session) == turn_id || !has_later_prompt) {
        return running_turn_info(session, turn);
    }
    // A failed turn reports the error the engine recorded on the failed
    // assistant message (`Event::Error { failed_message }`).
    let (error_code, error_message) = assistant
        .filter(|message| message.finish == Some(hya_native_v3_wire::domain::FinishReason::Error))
        .and_then(|message| message.error.as_ref())
        .map(|error| (error.code.clone(), error.message.clone()))
        .unwrap_or_default();
    match assistant.map_or(admitted, |message| message.finish) {
        Some(reason) => finished_turn(session, turn, reason, error_code, error_message),
        None => pb::TurnInfo {
            state: pb::TurnState::Admitted as i32,
            ..running_turn_info(session, turn)
        },
    }
}

fn finished_turn(
    session: SessionId,
    turn: &str,
    reason: FinishReason,
    error_code: String,
    error_message: String,
) -> pb::TurnInfo {
    let state = match reason {
        FinishReason::Error => pb::TurnState::Failed,
        FinishReason::Cancelled => pb::TurnState::Cancelled,
        _ => pb::TurnState::Finished,
    };
    pb::TurnInfo {
        id: turn.to_owned(),
        session: session.to_string(),
        state: state as i32,
        finish: super::convert::finish_reason(reason),
        error_code,
        error_message,
    }
}

fn failed_turn(session: SessionId, turn: &str, error: &V2Error) -> pb::TurnInfo {
    finished_turn(
        session,
        turn,
        FinishReason::Error,
        error.code.as_str().to_owned(),
        error.message.clone(),
    )
}

async fn create_turn(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<pb::CreateTurnRequest>,
) -> Result<Json<pb::CreateTurnResponse>, V2Error> {
    let session = parse_session(&id)?;
    ensure_session(&st, session).await?;
    st.engine.ensure_external_turn_allowed(session).await?;

    match request.kind {
        Some(Kind::Prompt(prompt)) => {
            let attachments = prompt_attachments(prompt.attachments)?;
            let turn = prepare_turn(&st, session, None).await?;
            let run = st.start_run(session).ok_or_else(V2Error::session_busy)?;
            let message = MessageId::new();
            let admission = Admission::Prompt {
                message,
                text: prompt.text,
                attachments,
            };
            spawn_turn_run(&st, session, run, turn, admission).await?;
            Ok(Json(running_turn(session, &message.to_string())))
        }
        Some(Kind::Command(command)) => {
            let explicit_model =
                (!command.model.trim().is_empty()).then(|| ModelRef::new(command.model.trim()));
            let turn = prepare_turn(&st, session, explicit_model).await?;
            let run = st.start_run(session).ok_or_else(V2Error::session_busy)?;
            let message = MessageId::new();
            let admission = Admission::Command {
                message,
                command: command.command,
                arguments: command.arguments,
                text: command.text,
            };
            spawn_turn_run(&st, session, run, turn, admission).await?;
            Ok(Json(running_turn(session, &message.to_string())))
        }
        Some(Kind::Shell(shell)) => {
            let mut agent =
                crate::server::support::session_turn::session_agent(&st, session, None).await?;
            let explicit_agent = shell.agent.trim();
            let agent_override = if explicit_agent.is_empty() {
                None
            } else {
                let name = hya_native_v3_wire::domain::AgentName::new(explicit_agent);
                agent.name = name.clone();
                Some(name)
            };
            let run = st.start_run(session).ok_or_else(V2Error::session_busy)?;
            let message = MessageId::new();
            let completion = run.admitted(message);
            // The task owns the shell turn from its lease acquisition to its
            // closing pair; the handler waits for the exact outcome returned
            // directly from the engine (no post-lease projection read race).
            let task = st.clone();
            let info = tokio::spawn(async move {
                let outcome = async {
                    refuse_if_stopping(&task)?;
                    let lease = task.engine.try_begin_session_turn(session).await?;
                    task.engine.prepare_turn_runtime(&lease).await?;
                    // An unclaimed ! leaves model and archive state alone.
                    let claimed = task
                        .engine
                        .claim_shell_command(session, shell.command.clone())
                        .await?;
                    crate::server::support::session_turn::keep_shell_model(&task, session, &shell)
                        .await?;
                    super::session::unarchive_for_turn(&task, session).await?;
                    Ok::<_, V2Error>(
                        task.engine
                            .run_claimed_shell(
                                session,
                                message,
                                &agent,
                                agent_override,
                                claimed,
                                run.token(),
                                Some(lease),
                            )
                            .await?,
                    )
                }
                .await;
                let turn = message.to_string();
                drop(run);
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        completion.publish(failed_turn(session, &turn, &error));
                        return Err(error);
                    }
                };
                let (error_code, error_message) = match outcome.error {
                    Some(msg) if outcome.finish == FinishReason::Error => {
                        ("shell_error".to_owned(), msg)
                    }
                    _ => (String::new(), String::new()),
                };
                let info = finished_turn(
                    session,
                    &outcome.message.to_string(),
                    outcome.finish,
                    error_code,
                    error_message,
                );
                completion.publish(info.clone());
                Ok(info)
            })
            .await
            .map_err(|error| V2Error::internal(format!("shell turn task failed: {error}")))??;
            Ok(Json(pb::CreateTurnResponse { turn: Some(info) }))
        }
        None => Err(V2Error::invalid_argument("missing turn kind")),
    }
}

/// Validate a prompt's attachments ([`crate::engine::attachments`]): image types
/// only, 10 MiB each, 20 MiB per turn. Any failure is `invalid_argument`.
fn prompt_attachments(
    attachments: Vec<pb::PromptAttachment>,
) -> Result<Vec<PromptAttachment>, V2Error> {
    let mut attachments = attachments
        .into_iter()
        .map(|attachment| PromptAttachment {
            name: attachment.name,
            mime: attachment.mime,
            data: attachment.data,
            path: Some(attachment.path),
        })
        .collect::<Vec<_>>();
    crate::engine::attachments::validate_prompt_attachments(&mut attachments)
        .map_err(|error| V2Error::invalid_argument(error.to_string()))?;
    Ok(attachments)
}

/// Refuse images for a model whose route declares no image input
/// (`Capabilities::image_input == Some(false)`); unknown support is allowed.
async fn ensure_image_input(
    st: &ServerState,
    session: SessionId,
    agent: &crate::engine::AgentSpec,
) -> Result<(), V2Error> {
    let (model, capabilities) = st
        .engine
        .root_turn_model_with_capabilities(session, agent)
        .await?;
    let image_input = capabilities.and_then(|capabilities| capabilities.image_input);
    if image_input == Some(false) {
        return Err(V2Error::invalid_argument(format!(
            "model `{model}` does not accept image input; switch to a model that does or send the prompt without attachments"
        )));
    }
    Ok(())
}

fn running_turn(session: SessionId, message: &str) -> pb::CreateTurnResponse {
    pb::CreateTurnResponse {
        turn: Some(running_turn_info(session, message)),
    }
}

fn running_turn_info(session: SessionId, turn: &str) -> pb::TurnInfo {
    pb::TurnInfo {
        id: turn.to_owned(),
        session: session.to_string(),
        state: pb::TurnState::Running as i32,
        ..Default::default()
    }
}

async fn get_turn(
    State(st): State<ServerState>,
    AxumPath((id, turn)): AxumPath<(String, String)>,
) -> Result<Json<pb::TurnInfo>, V2Error> {
    let session = parse_session(&id)?;
    ensure_session(&st, session).await?;
    let projection = st.engine.read_projection_shared(session).await?;
    Ok(Json(turn_info(&st, session, &turn, &projection)))
}

async fn wait_turn(
    State(st): State<ServerState>,
    AxumPath((id, turn)): AxumPath<(String, String)>,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> Result<Json<pb::TurnInfo>, V2Error> {
    let request: pb::WaitTurnRequest =
        super::query_request(&[("session", id.as_str()), ("turn", turn.as_str())], &query)?;
    Ok(Json(wait_turn_info(&st, request).await?))
}

pub(super) async fn wait_turn_info(
    st: &ServerState,
    request: pb::WaitTurnRequest,
) -> Result<pb::TurnInfo, V2Error> {
    let session = parse_session(&request.session)?;
    // Subscribe before any await. A racing completion is either retained by
    // this receiver or already available from the historical projection.
    let Some(mut completion) = request
        .turn
        .parse()
        .ok()
        .and_then(|turn| st.runs.subscribe_completion(session, turn))
    else {
        ensure_session(st, session).await?;
        let projection = st.engine.read_projection_shared(session).await?;
        return Ok(projected_turn_info(
            st,
            session,
            &request.turn,
            &projection,
            false,
        ));
    };
    let done = async {
        completion
            .wait_for(Option::is_some)
            .await
            .map(|info| info.clone())
    };
    let result = if request.timeout_ms == 0 {
        done.await
    } else {
        let timeout = Duration::from_millis(request.timeout_ms.min(600_000));
        match tokio::time::timeout(timeout, done).await {
            Ok(result) => result,
            Err(_) => Ok(completion.borrow().clone()),
        }
    };
    match result {
        Ok(Some(CompletionResult::Finished(info))) => Ok(info),
        Ok(Some(CompletionResult::Deleted)) => Err(V2Error::session_not_found(&request.session)),
        Ok(None) => Ok(running_turn_info(session, &request.turn)),
        Err(_) => Err(V2Error::internal(
            "the turn task ended without publishing its result",
        )),
    }
}

async fn cancel_turn(
    State(st): State<ServerState>,
    AxumPath((id, turn)): AxumPath<(String, String)>,
    body: axum::body::Bytes,
) -> Result<Json<pb::TurnInfo>, V2Error> {
    let session = parse_session(&id)?;
    let only_if_current = !body.is_empty()
        && serde_json::from_slice::<pb::CancelTurnRequest>(&body)
            .map_err(|error| V2Error::invalid_argument(error.to_string()))?
            .only_if_current;
    st.interactive(async {
        let finish = st.engine.finish_user_stop(session);
        let signalled = if only_if_current {
            if st.runs.admitted_turn(session).is_some() {
                st.runs.cancel_matching(session, &turn, || {
                    st.engine.cancel_user_turn(session);
                })
            } else {
                turn.parse()
                    .is_ok_and(|message| st.engine.cancel_user_turn_matching(session, message))
            }
        } else {
            st.engine.cancel_user_turn(session) | st.runs.cancel(session)
        };
        if signalled {
            let engine = st.engine.clone();
            st.spawn_background(async move {
                finish.await;
                if !only_if_current {
                    let _ = engine.cancel_service_work(session).await;
                }
            });
            return Ok(Json(pb::TurnInfo {
                id: turn,
                session: session.to_string(),
                state: pb::TurnState::Cancelled as i32,
                finish: pb::FinishReason::Cancelled as i32,
                ..Default::default()
            }));
        }
        let was_active = st.runs.is_busy(session) || st.engine.turn_active(session);
        if !was_active {
            ensure_session(&st, session).await?;
        }
        let cancelled = !only_if_current && st.cancel_run(session).await;
        let projection = st.engine.read_projection_shared(session).await?;
        let mut info = turn_info(&st, session, &turn, &projection);
        if cancelled {
            info.state = pb::TurnState::Cancelled as i32;
            info.finish = pb::FinishReason::Cancelled as i32;
        }
        Ok(Json(info))
    })
    .await
}

#[cfg(test)]
mod admission_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::engine::{
        AgentCatalog, AgentSpec, CreateSession, EventBus, RuntimeRegistry, SessionEngine,
    };
    use crate::provider::ProviderRouter;
    use crate::tool::{PermissionPlane, PermissionRules};
    use futures::future::BoxFuture;
    use hya_native_v3_wire::domain::{AgentName, Event, ModelRef};

    async fn fixture() -> (
        crate::server::AppState,
        ServerState,
        Arc<AgentSpec>,
        SessionId,
    ) {
        fixture_with_store(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            None,
        )
        .await
    }

    async fn fixture_with_store(
        store: crate::store::SessionStore,
        stop_hook: Option<Arc<dyn crate::tool::host_runtime::NativeHook>>,
    ) -> (
        crate::server::AppState,
        ServerState,
        Arc<AgentSpec>,
        SessionId,
    ) {
        let catalog = crate::bundle::BundleCatalog::from_prepared(&[]).unwrap();
        let runtime = RuntimeRegistry::from_snapshot(
            crate::tool::ToolRegistry::default().snapshot(),
            Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
        );
        let (permission, _) = PermissionPlane::new(PermissionRules::default());
        let engine = SessionEngine::new(
            store,
            Arc::new(ProviderRouter::new()),
            Arc::new(runtime),
            permission,
            EventBus::default(),
        );
        let engine = Arc::new(match stop_hook {
            Some(hook) => engine.with_hooks(hook),
            None => engine,
        });
        let agent = Arc::new(AgentSpec {
            name: AgentName::new(crate::engine::BARE_AGENT_ID),
            model: ModelRef::new("hya/offline"),
            workdir: std::env::temp_dir(),
            system_prompt: String::new(),
            reasoning: None,
        });
        engine
            .store()
            .claim_runtime_owner(engine.runtime_owner())
            .unwrap();
        let app = crate::server::AppState::builder(engine.clone(), agent.clone()).build();
        let st = ServerState::clone(&app);
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Project,
            })
            .await
            .unwrap();
        (app, st, agent, session)
    }

    struct PausedProvider;

    #[async_trait::async_trait]
    impl crate::provider::Provider for PausedProvider {
        fn id(&self) -> &str {
            "hya"
        }

        fn capabilities(&self, _: &ModelRef) -> Option<crate::provider::Capabilities> {
            Some(crate::provider::Capabilities {
                streaming_tool_calls: true,
                ..Default::default()
            })
        }

        async fn stream(
            &self,
            _: crate::provider::CompletionRequest,
            _: SessionId,
            _: MessageId,
        ) -> Result<crate::provider::EventStream, crate::provider::ProviderError> {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    struct SlowStop(tokio::sync::Notify);

    impl crate::tool::host_runtime::NativeHook for SlowStop {
        fn id(&self) -> &str {
            "slow-stop"
        }
        fn hook_points(&self) -> &[crate::tool::host_runtime::HookPoint] {
            &[crate::tool::host_runtime::HookPoint::TurnStop]
        }
        fn turn_stop<'a>(
            &'a self,
            _: crate::tool::host_runtime::NativeTurnStopInput,
        ) -> BoxFuture<'a, Result<bool, crate::tool::host_runtime::HostError>> {
            Box::pin(async move {
                self.0.notify_one();
                std::future::pending().await
            })
        }
    }

    #[tokio::test]
    async fn interactive_http_and_grpc_finish_during_three_times_step_capacity() {
        use crate::tool::{Action, Resource};
        use axum::body::Body;
        use axum::http::Request;
        use hya_api::v2::{
            interactions_client::InteractionsClient, session_client::SessionClient,
            turn_client::TurnClient,
        };
        use tower::ServiceExt as _;

        let dir = std::env::temp_dir().join(format!("hya-admission-{}", SessionId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::SessionStore::connect(dir.join("sessions.db").to_str().unwrap())
            .await
            .unwrap();
        let stop_hook = Arc::new(SlowStop(tokio::sync::Notify::new()));
        let (_, st, agent, first) = fixture_with_store(store, Some(stop_hook.clone())).await;
        let engine = st.engine.clone();
        let mut policy = crate::engine::StreamGovernorPolicy::default();
        policy.depths[0].steps = 1;
        policy.depths[0].streams = 1;
        policy.queue_capacity = 1;
        engine.configure_stream_governor(policy).unwrap();
        engine.publish_provider_catalog(
            Arc::new(ProviderRouter::new().with(Arc::new(PausedProvider))),
            Arc::new(crate::provider::ProviderCatalogSnapshot::build(
                Vec::new(),
                Vec::new(),
                None,
            )),
        );
        let (plane, requests) = PermissionPlane::new(PermissionRules::default());
        let app = crate::server::AppState::builder(engine.clone(), agent.clone())
            .with_permission_requests(requests)
            .build();
        let state = app.server_state();
        let http = crate::server::router(app.clone());
        let grpc = crate::server::V2Grpc::new(app.clone());

        let start = |session: SessionId| {
            create_turn(
                State(state.clone()),
                AxumPath(session.to_string()),
                Json(pb::CreateTurnRequest {
                    session: session.to_string(),
                    kind: Some(Kind::Prompt(pb::PromptTurn {
                        text: "hold".into(),
                        ..Default::default()
                    })),
                }),
            )
        };
        let new_session = || {
            engine.create(CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Project,
            })
        };
        let engine_ref = &engine;
        let poll = |stage, ready: fn(crate::engine::DepthAdmissionMetrics) -> bool| async move {
            if tokio::time::timeout(Duration::from_secs(5), async {
                while !ready(engine_ref.stream_governor_metrics()[0]) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_err()
            {
                panic!(
                    "{stage}: {:?}
{:#?}",
                    engine_ref.stream_governor_metrics(),
                    engine_ref.replay(first).await.unwrap()
                );
            }
        };
        start(first)
            .await
            .map_err(|err| err.text().to_owned())
            .unwrap();
        poll("active", |metrics| metrics.streams.active == 1).await;
        start(new_session().await.unwrap())
            .await
            .map_err(|err| err.text().to_owned())
            .unwrap();
        poll("queued", |metrics| metrics.steps.queue_depth == 1).await;
        // The third turn finds the step and its queue full: both transports
        // refuse it before anything is admitted.
        let excess = new_session().await.unwrap();
        let Err(refused) = start(excess).await else {
            panic!("the excess turn was admitted");
        };
        assert_eq!(refused.code, hya_api::error::Code::Overloaded);
        assert_eq!(refused.code.http_status(), 429);
        let refused = TurnClient::new(grpc.clone())
            .create_turn(pb::CreateTurnRequest {
                session: excess.to_string(),
                kind: Some(Kind::Prompt(pb::PromptTurn {
                    text: "hold".into(),
                    ..Default::default()
                })),
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            refused.metadata().get(V2Error::GRPC_ERROR_CODE_HEADER),
            Some(&tonic::metadata::MetadataValue::from_static("overloaded"))
        );
        assert_eq!(engine.stream_governor_metrics()[0].steps.rejected, 2);
        assert!(
            !engine
                .replay(excess)
                .await
                .unwrap()
                .iter()
                .any(|envelope| matches!(
                    envelope.event,
                    hya_native_v3_wire::domain::Event::MessageStarted {
                        role: hya_native_v3_wire::domain::Role::User,
                        ..
                    }
                )),
            "a refused turn admits no prompt"
        );

        let control = new_session().await.unwrap();
        let cancel_session = engine
            .create(CreateSession {
                parent: Some(control),
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Project,
            })
            .await
            .unwrap();
        let mut timings = [Vec::new(), Vec::new(), Vec::new()];
        tokio::time::timeout(Duration::from_secs(20), async {
            for sample in 0..100 {
                let plane = plane.for_session(control);
                let ask = tokio::spawn(async move {
                    plane
                        .assert(Action::Bash, Resource::Command("true".into()))
                        .await
                });
                let request = loop {
                    if let Some(ask) = state.permission_requests.list().await.pop() {
                        break ask.id;
                    }
                    tokio::task::yield_now().await;
                };
                let mode = if sample % 2 == 0 { "yolo" } else { "manual" };
                let turn = start(cancel_session)
                    .await
                    .map_err(|err| err.text().to_owned())
                    .unwrap()
                    .0
                    .turn
                    .unwrap()
                    .id;
                let reply = async {
                    let started = std::time::Instant::now();
                    let response = InteractionsClient::new(grpc.clone())
                        .respond_interaction(tonic::Request::new(pb::RespondInteractionRequest {
                            request,
                            response: Some(pb::respond_interaction_request::Response::Permission(
                                pb::PermissionResponse {
                                    allowed: true,
                                    persist: false,
                                },
                            )),
                        }))
                        .await
                        .unwrap()
                        .into_inner();
                    assert!(response.applied);
                    started.elapsed()
                };
                let set_mode = async {
                    let started = std::time::Instant::now();
                    let info = SessionClient::new(grpc.clone())
                        .update_session(tonic::Request::new(pb::UpdateSessionRequest {
                            session: first.to_string(),
                            permission_mode: Some(mode.into()),
                            ..Default::default()
                        }))
                        .await
                        .unwrap()
                        .into_inner();
                    assert_eq!(info.permission_mode, mode);
                    started.elapsed()
                };
                let cancel = async {
                    let body = if sample % 2 == 0 {
                        Body::from(r#"{"onlyIfCurrent":true}"#)
                    } else {
                        Body::empty()
                    };
                    let started = std::time::Instant::now();
                    let response = http
                        .clone()
                        .oneshot(
                            Request::post(format!(
                                "/v2/sessions/{cancel_session}/turns/{turn}/cancel"
                            ))
                            .body(body)
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), axum::http::StatusCode::OK);
                    let response: pb::TurnInfo = serde_json::from_slice(
                        &axum::body::to_bytes(response.into_body(), 4096)
                            .await
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(response.state, pb::TurnState::Cancelled as i32);
                    started.elapsed()
                };
                let (offered, reply, mode, cancel) =
                    tokio::join!(start(excess), reply, set_mode, cancel);
                assert!(
                    matches!(&offered, Err(error) if error.code == hya_api::error::Code::Overloaded),
                    "the excess turn was admitted"
                );
                timings[0].push(reply);
                timings[1].push(mode);
                timings[2].push(cancel);
                ask.await.unwrap().unwrap();
                while state.runs.is_busy(excess) || state.runs.is_busy(cancel_session) {
                    tokio::task::yield_now().await;
                }
                let metrics = engine.stream_governor_metrics()[0];
                assert_eq!((metrics.streams.active, metrics.steps.queue_depth), (1, 1));
                assert_eq!(metrics.steps.rejected, sample + 3);
            }
            stop_hook.0.notified().await;
        })
        .await
        .unwrap();
        for (action, samples) in ["reply", "mode", "cancel"].into_iter().zip(&mut timings) {
            samples.sort_unstable();
            eprintln!("3x overload {action} p99: {:?}", samples[98]);
            assert!(
                samples[98] <= Duration::from_millis(200),
                "{action}: {:?}",
                samples[98]
            );
        }
        app.shutdown().await;
        drop((grpc, state, engine, st, app));
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct HeldStop {
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    impl crate::tool::host_runtime::NativeHook for HeldStop {
        fn id(&self) -> &str {
            "held-stop"
        }
        fn hook_points(&self) -> &[crate::tool::host_runtime::HookPoint] {
            &[crate::tool::host_runtime::HookPoint::TurnStop]
        }
        fn turn_stop<'a>(
            &'a self,
            _: crate::tool::host_runtime::NativeTurnStopInput,
        ) -> BoxFuture<'a, Result<bool, crate::tool::host_runtime::HostError>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.resume.notified().await;
                Ok(false)
            })
        }
    }

    #[tokio::test]
    async fn delayed_matching_cancel_spares_a_replacement_descendant_turn() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let hook = Arc::new(HeldStop {
                entered: Default::default(),
                resume: Default::default(),
            });
            let store = crate::store::SessionStore::connect_memory().await.unwrap();
            let (_app, st, agent, root) = fixture_with_store(store, Some(hook.clone())).await;
            let engine = st.engine.clone();
            engine.publish_provider_catalog(
                Arc::new(ProviderRouter::new().with(Arc::new(PausedProvider))),
                Arc::new(crate::provider::ProviderCatalogSnapshot::build(
                    Vec::new(),
                    Vec::new(),
                    None,
                )),
            );
            let child = engine
                .create(CreateSession {
                    parent: Some(root),
                    agent: agent.name.clone(),
                    model: agent.model.clone(),
                    workdir: agent.workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                })
                .await
                .unwrap();
            let old_child = engine.try_begin_turn(child).unwrap();
            let root_lease = engine.try_begin_turn(root).unwrap();
            let run = st.start_run(root).unwrap();
            let prompt = MessageId::new();
            run.admitted(prompt);
            // The server's own background drivers run until shutdown.
            let drivers = st.tasks.len();
            let reply = cancel_turn(
                State(st.clone()),
                AxumPath((root.to_string(), prompt.to_string())),
                axum::body::Bytes::from_static(br#"{"onlyIfCurrent":true}"#),
            )
            .await
            .map_err(|error| error.text().to_owned())
            .unwrap();
            assert_eq!(reply.0.state, pb::TurnState::Cancelled as i32);
            assert!(run.token().is_cancelled());
            hook.entered.notified().await;
            drop((old_child, root_lease, run));

            engine
                .admit_user_prompt(child, "replacement".into())
                .await
                .unwrap();
            let caller = tokio_util::sync::CancellationToken::new();
            let replacement = tokio::spawn({
                let engine = engine.clone();
                let caller = caller.clone();
                async move { engine.run_turn(child, &agent, caller).await }
            });
            while engine.stream_governor_metrics()[1].streams.active != 1 {
                tokio::task::yield_now().await;
            }
            hook.resume.notify_one();
            while st.tasks.len() != drivers {
                tokio::task::yield_now().await;
            }
            assert_eq!(engine.stream_governor_metrics()[1].streams.active, 1);
            assert!(!replacement.is_finished());
            caller.cancel();
            let _ = replacement.await.unwrap();
        })
        .await
        .unwrap();
    }

    fn message(
        session: SessionId,
        message: MessageId,
        role: hya_native_v3_wire::domain::Role,
    ) -> [Event; 2] {
        [
            Event::MessageStarted {
                session,
                message,
                role,
                agent: None,
                model: None,
            },
            Event::MessageFinished {
                session,
                message,
                role,
                finish: hya_native_v3_wire::domain::FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ]
    }

    #[path = "wait_tests.rs"]
    mod wait_tests;

    #[tokio::test]
    async fn resident_wake_keeps_the_turn_running_until_a_later_admission() {
        use hya_native_v3_wire::domain::Role;
        let (app, st, _, session) = fixture().await;
        let engine = st.engine.clone();
        let (turn, later) = (MessageId::new(), MessageId::new());
        let mut events = Vec::new();
        // A resident wake appends a user message inside the admitted run.
        for (id, role) in [
            (turn, Role::User),
            (MessageId::new(), Role::Assistant),
            (MessageId::new(), Role::User),
        ] {
            events.extend(message(session, id, role));
        }
        engine.store().append_events(session, events).await.unwrap();
        let run = st.start_run(session).unwrap();
        run.admitted(turn);
        let state = |projection: &hya_native_v3_wire::domain::Projection| {
            turn_info(&st, session, &turn.to_string(), projection).state
        };
        let projection = engine.read_projection_shared(session).await.unwrap();
        assert_eq!(state(&projection), pb::TurnState::Running as i32);
        drop(run);
        engine
            .store()
            .append_events(session, message(session, later, Role::User).into())
            .await
            .unwrap();
        let run = st.start_run(session).unwrap();
        run.admitted(later);
        let projection = engine.read_projection_shared(session).await.unwrap();
        assert_eq!(state(&projection), pb::TurnState::Finished as i32);
        drop(run);
        app.shutdown().await;
    }

    #[tokio::test]
    async fn o6_empty_and_failed_restores_release_both_reservations_before_reply() {
        let (app, mut st, agent, session) = fixture().await;
        let engine = st.engine.clone();
        for fail in [false, true] {
            let run = st.start_run(session).unwrap();
            if fail {
                engine.delete_session(session).await.unwrap();
            }
            st.admission_reply_hook = Some(Arc::new({
                let engine = engine.clone();
                let runs = st.runs.clone();
                move || {
                    assert!(
                        !engine.turn_active(session),
                        "reply retained the restore lease"
                    );
                    assert!(
                        !runs.is_busy(session),
                        "reply retained the server run guard"
                    );
                }
            }));
            let result = spawn_turn_run(
                &st,
                session,
                run,
                PreparedTurn {
                    agent: (*agent).clone(),
                    guidance: None,
                    external_dirs: Vec::new(),
                    explicit_model: None,
                },
                Admission::Restore,
            )
            .await;
            if fail {
                assert!(result.is_err());
            } else {
                assert!(
                    matches!(result, Ok(false)),
                    "{}",
                    result.err().map(|e| e.message).unwrap_or_default()
                );
            }
        }
        app.shutdown().await;
    }
}
