//! A table of legal prefix removals. Message and part ids never leave the host.
use super::super::request::{
    compacted_messages, head_marker, map_parts, refused_turns, score_alone, sent_parts,
};
use super::super::transcript::{CRITERIA_CHECKPOINT, collect_text};
use crate::modules::compaction::previous_summary;
use crate::{
    modules::{CompactionWindow, FoldAccess, FoldCut, FoldFile, FoldMessage, FoldTrigger},
    tool::{TargetAction, rewrite::ToolError},
};
use hya_domain::domain::context::{COMPACT_CONTEXT_MARKER, TOOL_RECOVERY_NOTICE_PREFIX};
use hya_domain::domain::{
    AgentName, Message, MessageId, MessageProjection, ModelRef, PartProjection, Projection, Role,
    StepCut, ToolPartState,
    context::{ReasoningReplayPolicy, current_turn_start},
    context_tokens::{TokenAccounting, TokenAccountingMode},
};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
};

pub(in crate::core_kernel::kernel) struct Snapshot<'a> {
    pub projection: &'a Projection,
    pub history: Vec<FoldMessage<'a>>,
    pub current_ref: Option<u64>,
    pub cuts: Vec<FoldCut>,
    pub previous: Option<String>,
    pub files: Vec<FoldFile<'a>>,
    pub prior_users: Vec<&'a [PartProjection]>,
    pub prior_edits: Vec<&'a str>,
    rows: &'a [MessageProjection],
    current: usize,
    first_row: u64,
    first_part: u64,
}

pub(super) struct Removal {
    pub from: MessageId,
    pub to: MessageId,
    pub count: u32,
    pub step_cut: Option<StepCut>,
}

fn closed(parts: &[PartProjection]) -> bool {
    !parts.iter().any(|p| {
        matches!(
            p,
            PartProjection::Tool {
                state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                ..
            }
        )
    })
}

impl<'a> Snapshot<'a> {
    pub fn new(
        projection: &'a Projection,
        message: MessageId,
        trigger: FoldTrigger,
        contracts: &dyn Fn(&str) -> Option<std::sync::Arc<crate::tool::ToolContract>>,
    ) -> Result<Option<Self>, ToolError> {
        let rows = compacted_messages(projection);
        let current = rows
            .iter()
            .position(|r| r.id == message)
            .ok_or_else(|| ToolError::Other("rewrite target is outside the live context".into()))?;
        let cur = &rows[current];
        let head = rows[..current]
            .iter()
            .rposition(|r| r.role == Role::User)
            .unwrap_or(current);
        let refused = refused_turns(projection);
        let mut boundaries = Vec::new();
        let mut earlier = false;
        let mut answered = false;
        for (i, r) in rows[..head].iter().enumerate() {
            if refused.contains(&r.id) || !is_summary_context(r) {
                continue;
            }
            if r.role == Role::User && answered {
                boundaries.push((i, None));
                answered = false;
            }
            if !closed(sent_parts(r)) {
                return Ok(None);
            }
            answered |= r.role == Role::Assistant;
            earlier = true;
        }
        let step = cur.last_step_start.unwrap_or(0).max(cur.folded_parts);
        let can_cut = !refused.contains(&message) && closed(&cur.parts[cur.folded_parts..step]);
        if can_cut && step > cur.folded_parts {
            boundaries.push((head, Some(step - 1)));
        } else if earlier {
            boundaries.push((head, None));
        }
        if trigger != FoldTrigger::Model
            && can_cut
            && cur.parts.len() > step
            && closed(&cur.parts[step..])
        {
            boundaries.push((head, Some(cur.parts.len() - 1)));
        }
        if boundaries.is_empty() {
            return Ok(None);
        }

        // Reserve disjoint ranges once per fold, including capacity for
        // one read fact per part and one modification per journaled change.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let parts: usize = rows.iter().map(|r| r.parts.len()).sum();
        let edits: usize = rows.iter().map(|r| r.file_changes.len()).sum();
        let start = NEXT.fetch_add(
            (rows.len() + parts * 2 + edits + boundaries.len()) as u64,
            Ordering::Relaxed,
        );
        let mut part = start + rows.len() as u64;
        let facts = part + parts as u64;
        let cuts_start = facts + (parts + edits) as u64;
        let mut first_part = part;
        let mut history = Vec::with_capacity(rows.len());
        let mut files = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let first = part;
            part += r.parts.len() as u64;
            if i == current {
                first_part = first;
            }
            if refused.contains(&r.id) || !is_summary_context(r) {
                continue;
            }
            let message_ref = start + i as u64;
            let mut calls = HashMap::new();
            for (index, p) in r.parts.iter().enumerate().skip(r.folded_parts) {
                if let PartProjection::Tool {
                    name,
                    call,
                    state: ToolPartState::Completed { input, .. },
                    ..
                } = p
                {
                    let part_ref = first + index as u64;
                    if !r.file_changes.is_empty() {
                        calls.insert(*call, part_ref);
                    }
                    if let Some(contract) = contracts(name.as_str())
                        && contract.action() == Some(TargetAction::Read)
                        && let Some(path) = contract
                            .target
                            .as_ref()
                            .and_then(|target| target.named(input))
                        && !path.is_empty()
                    {
                        files.push(FoldFile {
                            file_ref: facts + files.len() as u64,
                            message_ref,
                            part_ref: Some(part_ref),
                            access: FoldAccess::Read,
                            path,
                        });
                    }
                }
            }
            for change in r.file_changes.iter().filter(|f| !f.path.is_empty()) {
                files.push(FoldFile {
                    file_ref: facts + files.len() as u64,
                    message_ref,
                    part_ref: change.call.and_then(|call| calls.get(&call).copied()),
                    access: FoldAccess::Modified,
                    path: &change.path,
                });
            }
            history.push(FoldMessage {
                message_ref,
                role: r.role,
                current: i == current,
                parts: sent_parts(r),
                offset: r.folded_parts,
                first_part: first + r.folded_parts as u64,
                steps: &r.step_starts,
            });
        }
        let cuts = boundaries
            .into_iter()
            .enumerate()
            .map(|(n, (keep, end))| FoldCut {
                cut_ref: cuts_start + n as u64,
                kept_head: start + keep as u64,
                through_part: end.map(|i| first_part + i as u64),
                retained_tokens: 0,
            })
            .collect();
        let mut prior_users = Vec::new();
        let mut prior_edits = Vec::new();
        for r in &projection.session.messages[..projection.session.messages.len() - rows.len()] {
            if refused.contains(&r.id) {
                continue;
            }
            if r.role == Role::User {
                prior_users.push(r.parts.as_slice());
            }
            prior_edits.extend(
                r.file_changes
                    .iter()
                    .map(|c| c.path.as_str())
                    .filter(|p| !p.is_empty()),
            );
        }
        Ok(Some(Self {
            projection,
            history,
            current_ref: (!refused.contains(&message)).then_some(start + current as u64),
            cuts,
            previous: head_marker(rows).and_then(extract_prior_summary),
            files,
            prior_users,
            prior_edits,
            rows,
            current,
            first_row: start,
            first_part,
        }))
    }

    pub(super) fn removal(&self, cut: FoldCut) -> Removal {
        let head = (cut.kept_head - self.first_row) as usize;
        let cur = &self.rows[self.current];
        let step_cut = cut.through_part.map(|last| StepCut {
            through_part: cur.parts[(last - self.first_part) as usize].id(),
            kept_head: self.rows[head].id,
        });
        Removal {
            from: if head == 0 { cur.id } else { self.rows[0].id },
            to: if step_cut.is_some() {
                cur.id
            } else {
                self.rows[head - 1].id
            },
            count: u32::try_from(head + usize::from(step_cut.is_some())).unwrap_or(u32::MAX),
            step_cut,
        }
    }

    /// Score each retained batch once, then read all complete-turn suffixes
    /// from the same totals. Only the current message can have a partial cut.
    pub fn estimate(
        &mut self,
        msgs: &[Message],
        model: &ModelRef,
        window: Option<CompactionWindow>,
    ) {
        let replay = window.map_or(ReasoningReplayPolicy::None, |w| w.reasoning_replay);
        let images = window.is_some_and(|w| w.sends_tool_images);
        let accounting =
            TokenAccounting::new(TokenAccountingMode::Estimate).with_tool_images(images);
        let turn = current_turn_start(msgs);
        let last = msgs
            .iter()
            .rposition(|m| matches!(m, Message::Assistant { .. }));
        let mut suffix = vec![0u64; self.rows.len() + 1];
        let first = (self.cuts[0].kept_head - self.first_row) as usize;
        let mut positions = HashMap::new();
        for row in &self.history {
            let idx = (row.message_ref - self.first_row) as usize;
            if idx >= first {
                positions.insert(self.rows[idx].id, idx);
            }
        }
        let mut current = 0;
        let keep_current = self.cuts[0].through_part.is_none();
        for (i, m) in msgs.iter().enumerate() {
            if let Some(&index) = positions.get(&m.id()) {
                if index == self.current && !keep_current {
                    continue;
                }
                let cost =
                    score_alone(&accounting, replay, m, i, turn, images && last != Some(i)) as u64;
                suffix[index] += cost;
                if index == self.current {
                    current += cost;
                }
            }
        }
        for i in (first..self.rows.len()).rev() {
            suffix[i] += suffix[i + 1];
        }
        for cut in &mut self.cuts {
            let head = (cut.kept_head - self.first_row) as usize;
            cut.retained_tokens = suffix[head];
            if let Some(through) = cut.through_part {
                cut.retained_tokens -= current;
                let cur = &self.rows[self.current];
                let rest = &cur.parts[(through - self.first_part) as usize + 1..];
                if !rest.is_empty() {
                    let tail = Message::Assistant {
                        id: cur.id,
                        agent: AgentName::new(super::super::transcript::AGENT),
                        model: model.clone(),
                        parts: map_parts(rest),
                        finish: cur.finish,
                        tokens: None,
                        last_round: None,
                        last_step_start: Some(0),
                    };
                    cut.retained_tokens +=
                        score_alone(&accounting, replay, &tail, msgs.len(), turn, false) as u64;
                }
            }
        }
    }
}

fn is_summary_context(m: &MessageProjection) -> bool {
    if m.role != Role::System {
        return true;
    }
    let text = collect_text(&m.parts);
    ![
        COMPACT_CONTEXT_MARKER,
        CRITERIA_CHECKPOINT,
        TOOL_RECOVERY_NOTICE_PREFIX,
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}
pub(super) fn extract_prior_summary(m: &MessageProjection) -> Option<String> {
    previous_summary(&collect_text(&m.parts))
}
