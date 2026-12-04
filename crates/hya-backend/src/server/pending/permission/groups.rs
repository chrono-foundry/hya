use std::collections::{BTreeMap, HashSet, VecDeque};

use hya_native_v3_wire::domain::{MessageId, PermissionRequestId, SessionId, ToolCallId};
use hya_tool::permission_batch::{ApprovalGroupKey, EffectClass};
use hya_tool::{AskRequest, Decision};
use tokio_util::sync::CancellationToken;

use super::{PendingPermission, PermissionRequests, tool_call_args, tool_correlation};

const MAX_PENDING_GROUPS: usize = 32;
const CAP_DENIAL: &str = "Too many different approvals are pending. Narrow or batch the requests, for example by working in one directory.";

#[derive(Default)]
pub(super) struct Group {
    pub(super) key: Option<ApprovalGroupKey>,
    pub(super) effect: Option<EffectClass>,
    // A typed prompt's published membership cannot gain late reparks.
    pub(super) published: bool,
    pub(super) member_id: Option<PermissionRequestId>,
    pub(super) finished: Option<CancellationToken>,
    pub(super) followers: VecDeque<PendingPermission>,
}

impl Group {
    fn is_split(&self) -> bool {
        self.finished.is_some() && self.effect.is_none()
    }
}

type BatchCall = (SessionId, MessageId, ToolCallId);

impl PendingPermission {
    pub(super) fn batch_call(&self) -> Option<BatchCall> {
        self.group.finished.as_ref()?;
        Some((self.session?, self.message_id?, self.call_id?))
    }

    fn closed(&self) -> bool {
        self.reply.is_closed()
            || self
                .group
                .finished
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }
}

impl PermissionRequests {
    pub(super) async fn entry(
        &self,
        req: AskRequest,
        key: ApprovalGroupKey,
        finished: Option<CancellationToken>,
    ) -> PendingPermission {
        let (message_id, call_id) = tool_correlation(&self.store, &req).await;
        let tool = match (req.session, call_id) {
            (Some(session), Some(call)) => tool_call_args(&self.store, session, call).await,
            _ => None,
        };
        let effect = finished.as_ref().map(|_| key.effect());
        PendingPermission {
            session: req.session,
            message_id,
            call_id,
            tool,
            action: req.action,
            resource: req.resource,
            remember: req.remember,
            reply: req.reply,
            group: Group {
                key: Some(key),
                effect,
                member_id: Some(req.id),
                finished,
                ..Group::default()
            },
        }
    }

    pub(super) async fn publish_batch(
        &self,
        batch: crate::engine::engine::StepApprovalBatch,
        engine: &crate::engine::SessionEngine,
    ) {
        let crate::engine::engine::StepApprovalBatch {
            asks,
            finished,
            published,
            policy_current,
        } = batch;
        let mut entries = Vec::with_capacity(asks.len());
        for ask in asks {
            if finished.is_cancelled() {
                return;
            }
            let id = ask.request.id.to_string();
            let entry = self
                .entry(ask.request, ask.key, Some(finished.clone()))
                .await;
            entries.push((id, entry));
        }
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        if !policy_current() {
            let mut unresolved = Vec::new();
            let mut rejected = HashSet::new();
            for (id, entry) in entries {
                let decision = if let Some(session) = entry.session {
                    self.store
                        .with_interactive_reads(super::reevaluate(
                            engine,
                            session,
                            entry.action.clone(),
                            &entry.resource,
                            entry.tool.as_ref().map(|tool| tool.name.as_str()),
                        ))
                        .await
                } else {
                    None
                };
                if let Some(decision) = decision {
                    if matches!(decision, Decision::Reject { .. })
                        && let Some(call) = entry.batch_call()
                    {
                        rejected.insert(call);
                    }
                    let _ = entry.reply.send(for_waiter(&entry.group, decision));
                } else {
                    unresolved.push((id, entry));
                }
            }
            self.reject_siblings(&mut pending, &rejected, None);
            entries = unresolved
                .into_iter()
                .filter_map(|(id, entry)| {
                    if entry
                        .batch_call()
                        .is_some_and(|call| rejected.contains(&call))
                    {
                        let _ = entry.reply.send(Decision::Reject { feedback: None });
                        None
                    } else {
                        Some((id, entry))
                    }
                })
                .collect();
        }
        if let Some(session) = entries.first().and_then(|(_, entry)| entry.session) {
            let mut keys = pending_keys(&pending, session)
                .cloned()
                .collect::<HashSet<_>>();
            let mut new_heads = Vec::new();
            let mut entries = entries.into_iter().peekable();
            while let Some(first) = entries.next() {
                let call = first.1.call_id;
                let mut members = vec![first];
                while entries
                    .peek()
                    .is_some_and(|(_, entry)| entry.call_id == call)
                {
                    members.extend(entries.next());
                }
                let extra: HashSet<_> = members
                    .iter()
                    .filter_map(|(_, entry)| entry.group.key.as_ref())
                    .filter(|key| !keys.contains(*key))
                    .cloned()
                    .collect();
                if keys.len() + extra.len() > MAX_PENDING_GROUPS {
                    for (_, entry) in members {
                        let _ = entry.reply.send(cap_denial());
                    }
                    continue;
                }
                keys.extend(extra);
                for (id, entry) in members {
                    if self.insert(&mut pending, &id, entry) {
                        new_heads.push(id);
                    }
                }
            }
            for id in new_heads {
                self.publish_requested(
                    &id,
                    pending
                        .get_mut(&id)
                        .unwrap_or_else(|| unreachable!("new group head")),
                );
            }
        }
        let _ = published.send(());
    }

    pub(super) fn insert(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        id: &str,
        entry: PendingPermission,
    ) -> bool {
        if entry.closed() {
            return false;
        }
        if let Some(session) = entry.session {
            // The batch path checks the cap for all checks of a call together.
            if entry.group.finished.is_none()
                && let Some(key) = &entry.group.key
            {
                let keys = pending_keys(pending, session).collect::<HashSet<_>>();
                if !keys.contains(key) && keys.len() >= MAX_PENDING_GROUPS {
                    let _ = entry.reply.send(cap_denial());
                    return false;
                }
            }
            for head in pending
                .values_mut()
                .filter(|head| head.session == Some(session))
            {
                if head.group.is_split() {
                    continue;
                }
                if entry.group.key.is_some()
                    && entry.group.key == head.group.key
                    && entry.group.finished.is_some() == head.group.finished.is_some()
                    && if entry.group.finished.is_some() {
                        !head.group.published
                    } else {
                        head.remember == entry.remember && head.action == entry.action
                    }
                {
                    head.group.followers.push_back(entry);
                    return false;
                }
            }
        }
        pending.insert(id.to_owned(), entry);
        true
    }

    pub(super) fn prune(&self, pending: &mut BTreeMap<String, PendingPermission>) {
        let mut closed = Vec::new();
        for (id, entry) in pending.iter_mut() {
            entry.group.followers.retain(|item| !item.closed());
            if entry.closed() {
                closed.push(id.clone());
            }
        }
        for id in closed {
            if let Some(mut head) = pending.remove(&id) {
                self.rotate(
                    pending,
                    &id,
                    head.session,
                    std::mem::take(&mut head.group.followers),
                );
            }
        }
    }

    pub(super) async fn finish_message(&self, session: SessionId, message: MessageId) {
        let belongs = |entry: &PendingPermission| {
            entry.session == Some(session) && entry.message_id == Some(message)
        };
        let mut pending = self.inner.lock().await;
        let mut heads = Vec::new();
        for (id, head) in pending.iter_mut() {
            head.group.followers.retain(|entry| !belongs(entry));
            if belongs(head) {
                heads.push(id.clone());
            }
        }
        for id in heads {
            let mut head = pending
                .remove(&id)
                .unwrap_or_else(|| unreachable!("finished head in pending map"));
            self.rotate(
                &mut pending,
                &id,
                head.session,
                std::mem::take(&mut head.group.followers),
            );
        }
    }

    pub(super) fn reject_siblings(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        rejected: &HashSet<BatchCall>,
        feedback: Option<String>,
    ) {
        if rejected.is_empty() {
            return;
        }
        let rejected_call = |entry: &PendingPermission| {
            entry
                .batch_call()
                .is_some_and(|call| rejected.contains(&call))
        };
        let mut heads = Vec::new();
        for (id, head) in pending.iter_mut() {
            head.group.followers = std::mem::take(&mut head.group.followers)
                .into_iter()
                .filter_map(|entry| {
                    if rejected_call(&entry) {
                        let _ = entry.reply.send(Decision::Reject {
                            feedback: feedback.clone(),
                        });
                        None
                    } else {
                        Some(entry)
                    }
                })
                .collect();
            if rejected_call(head) {
                heads.push(id.clone());
            }
        }
        for id in heads {
            let mut head = pending
                .remove(&id)
                .unwrap_or_else(|| unreachable!("rejected head is pending"));
            self.rotate(
                pending,
                &id,
                head.session,
                std::mem::take(&mut head.group.followers),
            );
            let _ = head.reply.send(Decision::Reject {
                feedback: feedback.clone(),
            });
        }
    }

    pub(super) fn resolve_members(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        mut decisions: std::collections::HashMap<String, Decision>,
    ) {
        let mut heads = Vec::new();
        let mut rejected = HashSet::new();
        for (id, head) in pending.iter_mut() {
            head.group.followers = std::mem::take(&mut head.group.followers)
                .into_iter()
                .filter_map(|entry| {
                    let decision = entry
                        .group
                        .member_id
                        .and_then(|id| decisions.remove(&id.to_string()));
                    if let Some(decision) = decision {
                        if matches!(decision, Decision::Reject { .. })
                            && let Some(call) = entry.batch_call()
                        {
                            rejected.insert(call);
                        }
                        let _ = entry.reply.send(for_waiter(&entry.group, decision));
                        None
                    } else {
                        Some(entry)
                    }
                })
                .collect();
            let member = head
                .group
                .member_id
                .map_or_else(|| id.clone(), |id| id.to_string());
            if let Some(decision) = decisions.remove(&member) {
                if matches!(decision, Decision::Reject { .. })
                    && let Some(call) = head.batch_call()
                {
                    rejected.insert(call);
                }
                heads.push((id.clone(), decision));
            }
        }
        // Followers are resolved first so an already-decided member is
        // never published as a new interaction.
        for (id, decision) in heads {
            if let Some(mut head) = pending.remove(&id) {
                self.rotate(
                    pending,
                    &id,
                    head.session,
                    std::mem::take(&mut head.group.followers),
                );
                let _ = head.reply.send(for_waiter(&head.group, decision));
            }
        }
        self.reject_siblings(pending, &rejected, None);
    }

    pub(super) fn rotate(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        old_id: &str,
        session: Option<SessionId>,
        mut followers: VecDeque<PendingPermission>,
    ) {
        self.publish_resolved(session, old_id);
        followers.retain(|entry| !entry.closed());
        if let Some(mut next) = followers.pop_front() {
            let id = PermissionRequestId::new().to_string();
            next.group.followers = followers;
            self.publish_requested(&id, &mut next);
            pending.insert(id, next);
        }
    }
}

fn pending_keys(
    pending: &BTreeMap<String, PendingPermission>,
    session: SessionId,
) -> impl Iterator<Item = &ApprovalGroupKey> {
    pending
        .values()
        .filter(move |entry| entry.session == Some(session) && !entry.group.is_split())
        .filter_map(|entry| entry.group.key.as_ref())
}

fn for_waiter(group: &Group, decision: Decision) -> Decision {
    match decision {
        Decision::AllowOnce if group.finished.is_some() => Decision::AllowAlways,
        other => other,
    }
}

pub(super) fn cap_denial() -> Decision {
    Decision::Reject {
        feedback: Some(CAP_DENIAL.into()),
    }
}
