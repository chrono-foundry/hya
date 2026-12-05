//! Session workdir, turn-agent resolution, and shell model continuity helpers.

use std::path::PathBuf;

use crate::core_kernel::CoreError;
use crate::engine::AgentSpec;
use hya_native_v3_wire::domain::SessionId;

use crate::server::ServerState;

/// A session's recorded workdir. Every session has one; the server has no
/// working directory to fall back on (ADR-0024).
pub(crate) async fn session_workdir(
    st: &ServerState,
    session: SessionId,
) -> Result<PathBuf, CoreError> {
    st.engine
        .store()
        .read_projection_shared(session)
        .await?
        .session
        .workdir
        .as_ref()
        .map(PathBuf::from)
        .ok_or_else(|| CoreError::Invalid(format!("session not found: {session}")))
}

/// Resolve the turn's [`AgentSpec`] under the session's switched agent and model.
///
/// `model` is the model the turn will switch the session to, when it does.
pub(crate) async fn session_agent(
    st: &ServerState,
    session: SessionId,
    model: Option<&hya_native_v3_wire::domain::ModelRef>,
) -> Result<AgentSpec, CoreError> {
    let projection = st.engine.store().read_projection_shared(session).await?;
    let workdir = projection
        .session
        .workdir
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| CoreError::Invalid(format!("session not found: {session}")))?;
    let mut agent = (*st.agent).clone();
    agent.workdir = workdir;
    let active_name = projection
        .session
        .agent
        .clone()
        .unwrap_or_else(|| agent.name.clone());
    agent.name = active_name;
    // Effort is resolved per request by the engine (`effective_effort`):
    // suffix, Agent policy, stored preference, the active model's configured
    // default, then the global default. A startup Agent effort belongs to the
    // startup model, so a switched session drops it rather than carry it over.
    let active_model = model
        .or(projection.session.model.as_ref())
        .cloned()
        .unwrap_or_else(|| agent.model.clone());
    if active_model != agent.model {
        agent.reasoning = None;
    }
    agent.model = active_model;
    Ok(agent)
}

/// Persist a shell turn's client model selection for session continuity.
/// The turn itself runs under the session's agent and records no model.
pub(crate) async fn keep_shell_model(
    st: &crate::server::ServerState,
    session: SessionId,
    req: &hya_api::v2::ShellTurn,
) -> Result<(), CoreError> {
    if let Some(model) = &req.model {
        let provider = model.provider_id.trim();
        let model_id = model.model_id.trim();
        if !provider.is_empty() && !model_id.is_empty() {
            st.engine
                .switch_model(
                    session,
                    hya_native_v3_wire::domain::ModelRef::new(format!("{provider}/{model_id}")),
                )
                .await?;
        }
    }
    Ok(())
}
