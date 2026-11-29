//! This bundle's side of the team contract: the policy snapshot published
//! at admission, and the lead's unread mail as headless pending work.

use crate::model::{scope, team_projection};
use async_trait::async_trait;
use hya_proto::SessionId;
use hya_runtime_abi::{
    HeadlessRunPhase, HookPoint, HostError, NativeHeadlessRunInput, NativeHook,
    NativeSessionLifecycleInput, NativeTurnAdmitInput, NativeTurnAdmitOutcome, TurnStatus,
};

use crate::service::AgentChannelsService;
use crate::team_contract;

/// Hook id.
pub const CONTRACT_HOOK_ID: &str = "agent-channels-contract";

const POINTS: &[HookPoint] = &[
    HookPoint::TurnAdmit,
    HookPoint::HeadlessRun,
    HookPoint::SessionEnd,
];

/// Unread mail of the lead (`main`) on `root`'s log.
///
/// # Errors
/// [`HostError::Internal`] when the folded team state does not decode.
pub fn unread_root_mail(projection: &hya_proto::Projection) -> Result<u64, HostError> {
    let team = team_projection(projection)?;
    let cursor = team
        .roster
        .get(scope::ROOT_HANDLE)
        .map_or(0, |entry| entry.resident_cursor);
    Ok(team
        .unread_incoming_mail(scope::ROOT_HANDLE, cursor)
        .count() as u64)
}

/// The `run.headless` line for the lead's unread mail.
#[must_use]
pub fn unread_mail_line(unread: u64) -> Option<String> {
    (unread != 0).then(|| {
        format!(
            "Your inbox has {unread} unread message(s).\n  → Read and integrate the new mail before completing the run."
        )
    })
}

/// Hook over the service's host.
pub struct ContractHook {
    service: std::sync::Arc<AgentChannelsService>,
}

impl ContractHook {
    /// The hook over `service`.
    #[must_use]
    pub fn new(service: std::sync::Arc<AgentChannelsService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl NativeHook for ContractHook {
    fn id(&self) -> &str {
        CONTRACT_HOOK_ID
    }

    fn hook_points(&self) -> &[HookPoint] {
        POINTS
    }

    async fn turn_admit(
        &self,
        input: NativeTurnAdmitInput,
    ) -> Result<NativeTurnAdmitOutcome, HostError> {
        if let Some(agent) = &input.agent {
            let host = self.service.runtime()?;
            team_contract::publish_policy(host.as_ref(), input.session, agent).await?;
        }
        Ok(NativeTurnAdmitOutcome::Admit)
    }

    async fn session_end(&self, input: NativeSessionLifecycleInput) -> Result<(), HostError> {
        let Ok(host) = self.service.runtime() else {
            return Ok(());
        };
        // A session archived while its turn is still running still needs its
        // pinned policy snapshot until the turn ends.
        if matches!(
            host.turn_runner().turn_status(input.session).await,
            Ok(TurnStatus::Running)
        ) {
            return Ok(());
        }
        team_contract::clear_policy(host.as_ref(), input.session);
        Ok(())
    }

    async fn headless_run(
        &self,
        input: NativeHeadlessRunInput,
    ) -> Result<Option<String>, HostError> {
        if !matches!(input.phase, HeadlessRunPhase::TurnEnded { .. }) {
            return Ok(None);
        }
        let host = self.service.runtime()?;
        let root: SessionId = AgentChannelsService::team_root(host.as_ref(), input.session).await?;
        if root != input.session {
            return Ok(None);
        }
        Ok(unread_mail_line(unread_root_mail(
            &*host.session_store().read_projection(root).await?,
        )?))
    }
}
