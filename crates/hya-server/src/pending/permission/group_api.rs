use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

use hya_api::v2 as pb;
use hya_engine::SessionEngine;
use hya_proto::PermissionRequestId;
use hya_tool::permission_batch::{ApprovalScope, EffectClass, ScopedGrant};

use super::{PendingPermission, PermissionReply, PermissionRequests, V2Error};

fn member(entry: &PendingPermission) -> pb::PermissionGroupMember {
    pb::PermissionGroupMember {
        id: entry
            .group
            .member_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        message_id: entry
            .message_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        call_id: entry.call_id.map(|id| id.to_string()).unwrap_or_default(),
        action: super::action_name(entry.action.clone()),
        resource: entry.resource.pattern(),
        tool: entry
            .tool
            .as_ref()
            .map(|tool| tool.name.clone())
            .unwrap_or_default(),
        input: entry
            .tool
            .as_ref()
            .map(|tool| crate::v2::convert::to_struct(tool.input.clone())),
    }
}

pub(super) fn group_info(
    entry: &PendingPermission,
    can_save: bool,
) -> Option<pb::PermissionGroupInfo> {
    let key = entry.group.key.as_ref()?;
    let effect = entry.group.effect?;
    assert!(
        entry
            .group
            .followers
            .iter()
            .all(|member| member.group.effect == Some(effect)),
        "permission groups must have one effect class"
    );
    let effect = match effect {
        EffectClass::ReadOnly => "read_only",
        EffectClass::WorkspaceWrite => "workspace_write",
        EffectClass::ProcessExec => "process_exec",
        EffectClass::NetworkExternal => "network_external",
        EffectClass::SessionControl => "session_control",
        EffectClass::Irreversible => "irreversible",
    };
    use pb::ApprovalScope::*;
    let mut available_scopes = vec![Call as i32, Step as i32, Turn as i32, Session as i32];
    if can_save {
        available_scopes.push(Always as i32);
    }
    static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    Some(pb::PermissionGroupInfo {
        group_key: format!("{:016x}", KEYS.hash_one(key)),
        group_pattern: key.pattern.clone(),
        effect_class: effect.into(),
        member_count: (1 + entry.group.followers.len()) as u32,
        sample_members: std::iter::once(entry)
            .chain(&entry.group.followers)
            .take(3)
            .map(member)
            .collect(),
        available_scopes,
    })
}

impl PermissionRequests {
    pub(crate) async fn list_members(
        &self,
        id: &str,
        page: &Option<pb::PageRequest>,
    ) -> Result<pb::ListInteractionMembersResponse, V2Error> {
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        let entry = pending
            .get(id)
            .ok_or_else(|| V2Error::not_found("interaction not found"))?;
        if entry.group.effect.is_none() || entry.group.key.is_none() {
            return Err(V2Error::invalid_argument(
                "interaction has no permission group",
            ));
        }
        let (members, page) = crate::v2::catalog::paginate(
            std::iter::once(entry)
                .chain(&entry.group.followers)
                .collect(),
            page,
        )?;
        Ok(pb::ListInteractionMembersResponse {
            members: members.into_iter().map(member).collect(),
            page: Some(page),
        })
    }

    pub(crate) async fn reply_group(
        &self,
        engine: &SessionEngine,
        id: &str,
        response: pb::PermissionGroupResponse,
        control: Option<&dyn crate::PermissionsControl>,
    ) -> Result<bool, V2Error> {
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        let Some(entry) = pending.get(id) else {
            return Ok(false);
        };
        let (Some(key), Some(session), Some(_)) =
            (&entry.group.key, entry.session, entry.group.effect)
        else {
            return Err(V2Error::invalid_argument(
                "interaction has no permission group",
            ));
        };
        let decision = pb::PermissionGroupDecision::try_from(response.decision).ok();
        if decision != Some(pb::PermissionGroupDecision::Allow)
            && (response.scope != 0 || response.budget.is_some())
        {
            return Err(V2Error::invalid_argument("scope and budget require ALLOW"));
        }
        let reply = match decision {
            Some(pb::PermissionGroupDecision::DenyGroup) => PermissionReply::RejectGroup,
            Some(pb::PermissionGroupDecision::SplitIndividual) => {
                let mut entry = pending
                    .remove(id)
                    .unwrap_or_else(|| unreachable!("group held under the pending lock"));
                let followers = std::mem::take(&mut entry.group.followers);
                self.publish_resolved(Some(session), id);
                for mut waiter in std::iter::once(entry).chain(followers) {
                    // Keep the normalized selector for an individual legacy
                    // Always reply, but stop advertising or merging this group.
                    waiter.group.effect = None;
                    let id = PermissionRequestId::new().to_string();
                    self.publish_requested(&id, &mut waiter);
                    pending.insert(id, waiter);
                }
                return Ok(true);
            }
            Some(pb::PermissionGroupDecision::Allow) => {
                if response.budget == Some(0) {
                    return Err(V2Error::invalid_argument("budget must be positive"));
                }
                match pb::ApprovalScope::try_from(response.scope).ok() {
                    Some(pb::ApprovalScope::Call) if response.budget.unwrap_or(1) == 1 => {
                        PermissionReply::Once
                    }
                    Some(pb::ApprovalScope::Always) if response.budget.is_none() => {
                        PermissionReply::Always
                    }
                    Some(
                        scope @ (pb::ApprovalScope::Step
                        | pb::ApprovalScope::Turn
                        | pb::ApprovalScope::Session),
                    ) => {
                        let scope = match scope {
                            pb::ApprovalScope::Step => ApprovalScope::Step,
                            pb::ApprovalScope::Turn => ApprovalScope::Turn,
                            pb::ApprovalScope::Session => ApprovalScope::Session,
                            _ => unreachable!("matched a temporary group scope"),
                        };
                        engine
                            .issue_scoped_grant(
                                session,
                                ScopedGrant::new(key.clone(), scope, response.budget, 0),
                                None,
                            )
                            .ok_or_else(|| {
                                V2Error::new(
                                    hya_api::error::Code::FailedPrecondition,
                                    "the requested approval scope is no longer active",
                                )
                            })?;
                        let mut entry = pending
                            .remove(id)
                            .unwrap_or_else(|| unreachable!("group held under the pending lock"));
                        let followers = std::mem::take(&mut entry.group.followers);
                        self.publish_resolved(Some(session), id);
                        // Wake each parked check to reauthorize with the live grant.
                        // The execution gate charges budget and re-prompts if needed.
                        for waiter in std::iter::once(entry).chain(followers) {
                            let _ = waiter.reply.send(hya_tool::Decision::AllowAlways);
                        }
                        return Ok(true);
                    }
                    _ => {
                        return Err(V2Error::invalid_argument(
                            "invalid scope or budget for ALLOW",
                        ));
                    }
                }
            }
            _ => {
                return Err(V2Error::invalid_argument(
                    "unknown permission group decision",
                ));
            }
        };
        self.reply_locked(&mut pending, session, id, reply, None, control)
            .await
    }
}
