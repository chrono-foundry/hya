//! Startup: fence the claims a previous process left active, terminalize
//! their interrupted work, and stage their episodes. The episodes start at
//! `runtime.restored`, after the restore turns own their root leases.

use hya_proto::{OwnerRunId, SessionId};
use hya_runtime_abi::{HostError, HostRuntime};

use super::team::Slot;
use super::{Supervisor, lineage, lock};
use crate::claims::{FencedActorLease, list_active_actor_claims, take_over_actor_claim};
use crate::store::{self, Recovered};

pub(crate) struct Staged {
    root: SessionId,
    handle: String,
    agent: hya_proto::AgentName,
    lease: FencedActorLease,
    pending: bool,
}

impl Supervisor {
    pub(crate) async fn recover(
        &self,
        host: &dyn HostRuntime,
        owner: OwnerRunId,
    ) -> Result<(), HostError> {
        for stale in list_active_actor_claims(host, None).await? {
            if stale.claim.owner_run_id == owner {
                continue;
            }
            let actor = stale.claim.actor_id;
            let (root, _) = lineage(host, actor).await?;
            let lease = take_over_actor_claim(host, &stale, root, owner).await?;
            let team = store::team(host, root).await?;
            let Some(entry) = team
                .roster
                .values()
                .find(|entry| entry.session == actor && entry.mode.is_resident())
                .cloned()
            else {
                // Archived before the claim release committed.
                if team.archived.values().any(|entry| entry.session == actor) {
                    super::ending::release(host, &lease).await;
                    continue;
                }
                return Err(HostError::Internal(format!(
                    "active resident claim {actor} has no durable roster entry"
                )));
            };
            let work =
                store::recover_member(host, lease.claim, stale.claim.epoch, root, &entry.handle)
                    .await?;
            let cursor = entry.resident_cursor;
            let pending = matches!(
                work,
                Recovered::Queued | Recovered::Aborted { queued_after: true }
            ) || team.unread(&entry.handle, cursor).next().is_some();
            lock(&self.recovered).push(Staged {
                root,
                handle: entry.handle,
                agent: entry.agent_type,
                lease,
                pending,
            });
        }
        Ok(())
    }

    /// Install the staged episodes; later calls find nothing staged.
    pub(crate) async fn start_recovered(&self) -> Result<usize, HostError> {
        let staged = std::mem::take(&mut *lock(&self.recovered));
        let host = self.host()?;
        let mut count = 0;
        let mut roots = Vec::new();
        for member in staged {
            let registration = self.team_for(member.root);
            let _write = self.writes.lock().await;
            let actor = member.lease.claim.actor_id;
            // A restore turn may have ended or replaced the claim meanwhile.
            let current = crate::claims::read_actor_claim(host.as_ref(), actor).await?;
            if current.is_none_or(|current| current.claim != member.lease.claim) {
                continue;
            }
            if registration.lock().slots.contains_key(&actor) {
                return Err(HostError::Internal(format!(
                    "resident {actor} already has an episode"
                )));
            }
            let team = store::team(host.as_ref(), member.root).await?;
            let mut slot = Slot::new(member.handle.clone(), member.agent, Some(member.lease));
            slot.cursor = team.cursor(&member.handle);
            slot.pending =
                member.pending || team.unread(&member.handle, slot.cursor).next().is_some();
            registration.install_episode(actor, slot);
            count += 1;
            if !roots.contains(&member.root) {
                roots.push(member.root);
            }
        }
        // A restore turn admitted before its team existed went unwatched:
        // watch it now, so its end re-wakes the lead as any other turn's does.
        for root in roots {
            self.track_root_turn(host.as_ref(), root).await?;
        }
        Ok(count)
    }

    /// Text for the restore prompt of `session` (`session.restore`): the
    /// members whose last turn the shutdown cancelled.
    ///
    /// # Errors
    /// Store failures.
    pub async fn restore_suffix(&self, session: SessionId) -> Result<Option<String>, HostError> {
        let host = self.host()?;
        let team = store::team(host.as_ref(), session).await?;
        let candidates: Vec<(String, SessionId)> = team
            .roster
            .values()
            .map(|entry| (entry.handle.clone(), entry.session))
            .chain(
                team.archived
                    .values()
                    .filter(|entry| entry.reason == crate::model::ArchiveReason::Shutdown)
                    .map(|entry| (entry.handle.clone(), entry.session)),
            )
            .collect();
        let mut interrupted = Vec::new();
        for (handle, child) in candidates {
            if child == session {
                continue;
            }
            let projection = store::projection(host.as_ref(), child).await?;
            if projection
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role == hya_proto::Role::Assistant)
                .is_some_and(|message| {
                    message.finish == Some(hya_proto::FinishReason::Cancelled)
                        && message.cause == Some(hya_proto::FinishCause::Shutdown)
                })
            {
                interrupted.push(handle);
            }
        }
        Ok((!interrupted.is_empty()).then(|| {
            format!(
                "Interrupted subagents: {}. Their recovery is managed by the supervisor.",
                interrupted.join(", ")
            )
        }))
    }
}
