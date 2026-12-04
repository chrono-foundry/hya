//! Turn-owned contiguous history, suitable for lending to a v2 encoder.

use std::collections::{HashMap, HashSet};

use hya_native_v3_wire::domain::MessageId;
use hya_native_v3_wire::domain::context_tokens::TokenAccounting;
use hya_store::TranscriptChange;

use crate::core::kernel::rewrite::token_cache::{MessageMemo, RoundTokenCache, TranscriptTokens};

use super::canonical::HashCheckpoint;

use super::*;

/// Reuse rendered message buffers across rounds of a single turn.
///
/// History stays contiguous so native v2 HTTP protocols can encode it in place.
#[derive(Default)]
pub struct RenderedTranscriptCache {
    messages: Vec<Message>,
    notices: HashMap<MessageId, Notice>,
    seq: Option<u64>,
    attachment_count: usize,
    unchanged_prefix: usize,
    evicted: HashMap<MessageId, HashSet<PartId>>,
    tokens: RoundTokenCache,
    hash: HashCheckpoint,
}

#[derive(Clone, Copy)]
struct Notice {
    marker: bool,
    criteria: bool,
    deadline: bool,
    kernel: bool,
    continuation: bool,
}

impl Notice {
    fn new(row: &MessageProjection) -> Self {
        let text = collect_text(&row.parts);
        Self {
            marker: text.starts_with(COMPACT_CONTEXT_MARKER),
            criteria: text.starts_with(CRITERIA_CHECKPOINT),
            deadline: is_bare_transient_text(&text),
            kernel: is_kernel_notice(&text),
            continuation: super::super::is_empty_turn_notice(&text)
                || super::super::is_completion_check(&text),
        }
    }
}

impl RenderedTranscriptCache {
    /// Projection cut whose event tail the next update starts after.
    pub(crate) fn seq(&self) -> Option<u64> {
        self.seq
    }

    /// Update with the complete invalidations through this projection cut.
    /// Pass `None` on a cold load or gap to render directly from the projection.
    /// Attachment data grows by immutable blob key for the lifetime of the cache.
    pub fn update(
        &mut self,
        agent: &hya_native_v3_wire::domain::AgentName,
        projection: &Projection,
        model: &ModelRef,
        attachments: &AttachmentData,
        changes: Option<&[TranscriptChange]>,
    ) -> &[Message] {
        let _timer = PhaseTimer::new(hya_native_v3_wire::domain::bench::phase::MSGS_REBUILD);
        if changes.is_none() {
            self.tokens = RoundTokenCache::default();
            self.hash = HashCheckpoint::default();
            self.messages.clear();
            self.notices.clear();
            self.evicted.clear();
        }
        let mut changed_rows = HashMap::<MessageId, HashSet<PartId>>::new();
        let mut check_evictions = false;
        let mut deleted = HashSet::new();
        for change in changes.into_iter().flatten() {
            match *change {
                TranscriptChange::Part(message, part) => {
                    changed_rows.entry(message).or_default().insert(part);
                    self.notices.remove(&message);
                }
                TranscriptChange::PartDeleted(message, part) => {
                    deleted.insert(message);
                    changed_rows.entry(message).or_default().insert(part);
                    self.notices.remove(&message);
                }
                TranscriptChange::Files(message) => {
                    changed_rows.entry(message).or_default();
                }
                TranscriptChange::Extension => check_evictions = true,
            }
        }
        self.seq = Some(projection.last_seq);
        let new_attachments = self.attachment_count != attachments.len();
        self.attachment_count = attachments.len();

        let rows = &projection.session.messages;
        let latest_assistant = rows.iter().rfind(|row| row.role == Role::Assistant);
        let bare = agent.as_str() == super::super::AGENT
            && latest_assistant.is_some_and(|row| row.config_generation.is_none());
        let mut marker = None;
        let mut continuation = None;
        for (index, row) in rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.role == Role::System)
        {
            let notice = self
                .notices
                .entry(row.id)
                .or_insert_with(|| Notice::new(row));
            if notice.marker {
                marker = Some((index, row.id));
                continuation = None;
            }
            if notice.continuation {
                continuation = continuation.max(Some(row.id));
            }
        }
        let rows = &rows[marker.map_or(0, |(index, _)| index)..];
        let active = rows
            .iter()
            .rfind(|row| row.role == Role::Assistant)
            .map(|row| row.id);
        let mut assistant_part = None;

        let mut next = 0;
        let mut dirty = self.messages.len();
        for row in rows {
            let mut as_user = false;
            if row.role == Role::System {
                let notice = self.notices[&row.id];
                as_user = notice.kernel || (bare && notice.deadline);
                if (notice.kernel && continuation.is_some_and(|id| id > row.id))
                    || ((as_user || notice.criteria)
                        && !(marker.is_none_or(|(_, id)| id < row.id)
                            && latest_assistant.is_some_and(|assistant| {
                                assistant.id < row.id
                                    && assistant_part
                                        .get_or_insert_with(|| {
                                            sent_parts(assistant)
                                                .iter()
                                                .map(|part| part.id().as_uuid())
                                                .max()
                                        })
                                        .is_none_or(|part| part < row.id.as_uuid())
                            })))
                {
                    continue;
                }
            }
            if row.role == Role::Assistant && sent_parts(row).is_empty() {
                continue;
            }
            let active = active == Some(row.id);
            // Rewrites may move a marker or remove/reinsert a suffix. Keep
            // surviving entries by identity and leave unused entries at the end.
            let cached = self.messages[next..]
                .iter()
                .position(|item| item.id() == row.id);
            if let Some(offset) = cached {
                if offset != 0 {
                    self.messages[next..=next + offset].rotate_right(1);
                    dirty = dirty.min(next);
                }
                let cached = &mut self.messages[next];
                if let Message::Assistant {
                    agent: cached_agent,
                    model: cached_model,
                    parts: cached_parts,
                    finish,
                    tokens,
                    last_round,
                    last_step_start: start,
                    ..
                } = cached
                {
                    let served = row.served_model().unwrap_or(model);
                    let last = row.usage.as_ref().map(|usage| usage.last_round);
                    let step_start = last_step_start(row, active);
                    if cached_agent != agent
                        || cached_model != served
                        || *finish != row.finish
                        || *tokens != row.tokens
                        || *last_round != last
                        || *start != step_start
                    {
                        dirty = dirty.min(next);
                    }
                    if cached_agent != agent {
                        cached_agent.clone_from(agent);
                    }
                    if cached_model != served {
                        cached_model.clone_from(served);
                    }
                    *finish = row.finish;
                    *tokens = row.tokens;
                    *last_round = last;
                    *start = step_start;
                    let memo = self.tokens.messages.entry(row.id).or_default();
                    if update_parts(
                        cached_parts,
                        sent_parts(row),
                        changed_rows.get(&row.id),
                        deleted.contains(&row.id),
                        check_evictions,
                        self.evicted.entry(row.id).or_default(),
                        memo,
                    ) {
                        memo.update(cached);
                        dirty = dirty.min(next);
                    }
                } else if changed_rows.contains_key(&row.id)
                    || (new_attachments && !row.files.is_empty())
                    || (row.role == Role::System
                        && as_user != matches!(cached, Message::User { .. }))
                {
                    *cached = render_message(row, agent, model, attachments, active, as_user);
                    let mut memo = MessageMemo::default();
                    memo.update(cached);
                    self.tokens.messages.insert(row.id, memo);
                    dirty = dirty.min(next);
                }
            } else {
                if row.role == Role::Assistant {
                    self.evicted
                        .entry(row.id)
                        .or_default()
                        .extend(sent_parts(row).iter().filter_map(evicted_id));
                }
                let message = render_message(row, agent, model, attachments, active, as_user);
                let mut memo = MessageMemo::default();
                memo.update(&message);
                self.tokens.messages.insert(row.id, memo);
                self.messages.insert(next, message);
                dirty = dirty.min(next);
            }
            next += 1;
        }
        for removed in self.messages.drain(next..) {
            self.tokens.messages.remove(&removed.id());
            self.evicted.remove(&removed.id());
            dirty = dirty.min(next);
        }
        self.unchanged_prefix = dirty;
        if dirty < next || dirty == next && self.tokens.len() > next {
            self.tokens.update(&self.messages, dirty);
            self.hash.invalidate_from(dirty);
        }
        &self.messages
    }

    /// Leading messages retained unchanged by the most recent update.
    pub fn unchanged_prefix(&self) -> usize {
        self.unchanged_prefix
    }

    pub(crate) fn token_totals(&self) -> TranscriptTokens {
        self.tokens.totals()
    }

    /// Prepare admission estimates for one composed request and all of its candidates.
    /// Pass the length of the unchanged history prefix, or `None` when a hook
    /// replaced the history. Supply cached overhead only for unchanged instructions and tools.
    pub fn request_tokens(
        &self,
        request: &CompletionRequest,
        unchanged_messages: Option<usize>,
        overhead: Option<usize>,
    ) -> RequestTokenEstimate {
        let totals = unchanged_messages.map(|cut| self.tokens.with_suffix(&request.messages, cut));
        let overhead = overhead.unwrap_or_else(|| {
            let _timer = PhaseTimer::new(hya_native_v3_wire::domain::bench::phase::TOKEN_ESTIMATE);
            TokenAccounting::default().estimate_request(
                &[],
                request.system.as_deref(),
                &request.tools,
                hya_native_v3_wire::domain::context::ReasoningReplayPolicy::None,
            )
        });
        RequestTokenEstimate::new(totals, overhead)
    }

    /// Hash the composed request, reusing the prefix ahead of the active assistant.
    /// `unchanged_messages` is the length of the leading slice retained from the
    /// rendered transcript. Change `prompt_revision` when tool schemas change,
    /// or pass `None` for request-local schemas.
    pub fn request_sha256(
        &mut self,
        request: &CompletionRequest,
        prompt_revision: Option<u64>,
        unchanged_messages: usize,
    ) -> Result<String, CoreError> {
        let _timer = PhaseTimer::new(hya_native_v3_wire::domain::bench::phase::REQUEST_HASH);
        let cut = self
            .tokens
            .stable_prefix()
            .unwrap_or(request.messages.len())
            .min(unchanged_messages);
        self.hash
            .hash(request, prompt_revision, cut)
            .map_err(|error| CoreError::Invalid(format!("request content: {error}")))
    }

    /// Read the current history for compaction preflight.
    pub(crate) fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Lend the contiguous buffer to a round request.
    pub fn take_messages(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.messages)
    }

    /// Reclaim the unpatched buffer when the round finishes.
    pub fn reclaim_messages(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }
}

pub(crate) fn part_id(part: &Part) -> PartId {
    match part {
        Part::Text { id, .. }
        | Part::Reasoning { id, .. }
        | Part::Media { id, .. }
        | Part::Tool { id, .. } => *id,
    }
}

fn evicted_id(part: &PartProjection) -> Option<PartId> {
    match part {
        PartProjection::Tool {
            id,
            eviction_notice: Some(_),
            ..
        } => Some(*id),
        _ => None,
    }
}

fn update_parts(
    cached: &mut Vec<Part>,
    projected: &[PartProjection],
    changed: Option<&HashSet<PartId>>,
    deleted: bool,
    check_evictions: bool,
    evicted: &mut HashSet<PartId>,
    memo: &mut MessageMemo,
) -> bool {
    let mut updated = false;
    // In the append-only case the cached prefix is already in order. A
    // deletion or folded prefix can shift surviving entries to the left.
    if deleted
        || cached.len() > projected.len()
        || cached
            .first()
            .zip(projected.first())
            .is_some_and(|(a, b)| part_id(a) != b.id())
        || cached
            .last()
            .zip(projected.get(cached.len().saturating_sub(1)))
            .is_some_and(|(a, b)| part_id(a) != b.id())
    {
        let mut keep = 0;
        cached.retain(|part| {
            if projected
                .get(keep)
                .is_some_and(|next| next.id() == part_id(part))
            {
                keep += 1;
                true
            } else {
                let id = part_id(part);
                memo.forget_part(id);
                evicted.remove(&id);
                false
            }
        });
        memo.truncate(0);
        updated = true;
    }
    for id in changed.into_iter().flatten() {
        if let Some(index) = projected.iter().rposition(|part| part.id() == *id)
            && let Some(old) = cached.get_mut(index)
        {
            *old = map_part(&projected[index]);
            memo.replace_part(index, *id);
            updated = true;
        }
    }
    if check_evictions {
        for (index, (old, part)) in cached.iter_mut().zip(projected).enumerate() {
            if let PartProjection::Tool {
                id,
                eviction_notice,
                ..
            } = part
            {
                let had_notice = evicted.contains(id);
                if let Some(notice) = eviction_notice {
                    evicted.insert(*id);
                    if let Part::Tool {
                        state: ToolPartState::Completed { output, .. },
                        ..
                    } = old
                        && output.as_str() != Some(notice)
                    {
                        *old = map_part(part);
                        memo.replace_part(index, *id);
                        updated = true;
                    }
                } else if had_notice {
                    evicted.remove(id);
                    *old = map_part(part);
                    memo.replace_part(index, *id);
                    updated = true;
                }
            }
        }
    }
    for part in &projected[cached.len()..] {
        evicted.extend(evicted_id(part));
        memo.replace_part(cached.len(), part.id());
        cached.push(map_part(part));
        updated = true;
    }
    updated
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
