//! Temporary composition of the rendered transcript. Nothing here is journalled.
use super::{
    ContextBaseline, RenderedTranscriptCache, compacted_messages, head_marker, score_prefixes,
};
use crate::{
    modules::{
        ContextBudget, ContextBuilder, ContextInput, ContextItem, ContextKind, ContextMessage,
        ContextOrigin, ContextPlan, ContextTransfer, ContextUnit, ModuleError, ResultLimit,
    },
    tool::rewrite::ModelWindow,
};
use ModuleError::InvalidDecision;
use hya_domain::domain::{
    Message, MessageId, ModelRef, Part, PartId, Projection, Role, ToolPartState, ToolSchema,
    context::{ReasoningReplayPolicy, current_turn_start},
    context_tokens::TokenAccounting,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) struct ContextRequest<'a> {
    pub prompt_rev: u64,
    pub builder: &'a dyn ContextBuilder,
    pub deadline: Option<tokio::time::Instant>,
    pub projection: &'a Projection,
    pub model: &'a ModelRef,
    pub window: Option<ModelWindow>,
    pub overhead: usize,
    pub system: &'a str,
    pub tools: &'a [ToolSchema],
}

impl RenderedTranscriptCache {
    pub(crate) async fn build_context(
        &mut self,
        request: ContextRequest<'_>,
    ) -> Result<(Vec<Message>, Option<ContextEdits>), ModuleError> {
        let ContextRequest {
            builder,
            prompt_rev,
            deadline,
            projection,
            model,
            window,
            overhead,
            system,
            tools,
        } = request;
        let replay = window.map_or(ReasoningReplayPolicy::None, |w| w.reasoning_replay);
        let images = window.is_some_and(|w| w.sends_tool_images);
        let accounting = TokenAccounting::default().with_tool_images(images);
        let scores = score_prefixes(
            &mut self.token_prefixes,
            &self.messages,
            &accounting,
            replay,
            images,
            #[cfg(test)]
            &mut 0,
        );
        let turn = current_turn_start(&self.messages);
        let summary = head_marker(compacted_messages(projection)).map(|row| row.id);
        // A later segment or delivery can be separated from its opener by
        // another user row. Its turnId, not adjacency, defines the dependency.
        let mut links = HashMap::<MessageId, MessageId>::new();
        if let Some(entries) = projection
            .extensions
            .get("hya.steer")
            .and_then(Value::as_array)
        {
            for entry in entries {
                let payload = &entry["payload"];
                let Some(turn) = payload["turnId"].as_str().and_then(|id| id.parse().ok()) else {
                    continue;
                };
                let field = match entry["kind"].as_str() {
                    Some("applied") => "messageId",
                    Some("delivered") => "noticeId",
                    _ => continue,
                };
                for key in [field, "assistantId"] {
                    if let Some(id) = payload[key].as_str().and_then(|id| id.parse().ok()) {
                        links.insert(id, turn);
                    }
                }
            }
        }
        let mut ends = HashMap::new();
        let mut visible = Vec::with_capacity(self.messages.len());
        let mut parts = 0;
        for row in &self.rows {
            if visible.len() == row.msg_end {
                continue;
            }
            let linked = links.get(&row.id);
            if let Some(&turn) = linked {
                ends.insert(turn, row.msg_end);
            }
            let origin = match row.role {
                Role::User if linked.is_some() => ContextOrigin::Steering,
                Role::User => ContextOrigin::User,
                Role::Assistant => ContextOrigin::Assistant,
                Role::System if summary == Some(row.id) => ContextOrigin::Summary,
                Role::System => ContextOrigin::Notice,
            };
            for (batch, raw) in self.messages[visible.len()..row.msg_end].iter().enumerate() {
                let (role, count) = match raw {
                    Message::System { .. } => (Role::System, 1),
                    Message::User { parts, .. } => (Role::User, parts.len()),
                    Message::Assistant { parts, .. } => (Role::Assistant, parts.len()),
                };
                visible.push(ContextMessage {
                    origin,
                    role,
                    batch,
                    raw,
                    replay,
                    turn,
                    index: visible.len(),
                    first_part: parts,
                });
                parts += count as u64;
            }
        }
        // Disjoint, call-local ranges for units and result parts. No content hashes.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let start = NEXT.fetch_add(parts + visible.len() as u64 + 1, Ordering::Relaxed);
        for message in &mut visible {
            message.first_part += start;
        }
        let mut units = Vec::new();
        let mut begin = 0;
        let mut total = 0;
        let active = visible
            .iter()
            .rposition(|m| matches!(m.origin, ContextOrigin::User | ContextOrigin::Steering));
        while begin < visible.len() {
            let origin = visible[begin].origin;
            let mut end = begin + 1;
            if origin != ContextOrigin::Summary {
                let mut linked_end = begin;
                while end < visible.len() {
                    if let Some(&last) = ends.get(&visible[end - 1].raw.id()) {
                        linked_end = linked_end.max(last);
                    }
                    if end >= linked_end && visible[end].origin == ContextOrigin::User {
                        break;
                    }
                    end += 1;
                }
            }
            let messages = &visible[begin..end];
            let kind = match origin {
                ContextOrigin::Summary => ContextKind::Summary,
                _ if active.is_some_and(|i| (begin..end).contains(&i)) => ContextKind::ActiveTurn,
                ContextOrigin::User => ContextKind::HistoryTurn,
                _ => ContextKind::Notice,
            };
            let required = kind != ContextKind::HistoryTurn
                || messages.iter().any(|m| m.origin == ContextOrigin::Notice)
                || turn.is_some_and(|i| (begin..end).contains(&i));
            let through = scores.cumulative[end - 1].total;
            units.push(ContextUnit {
                unit_ref: start + parts + units.len() as u64,
                kind,
                required,
                estimated_tokens: through.saturating_sub(total),
                messages,
            });
            total = through;
            begin = end;
        }
        let binding = builder.binding();
        let transfer = binding.map(|_| {
            // Consume before awaiting. Cancellation and failed decisions leave
            // no basis for reuse, even if the receiver stored a candidate.
            let base = self.context_base.take().filter(|b| {
                b.keep > 0
                    && !visible.is_empty()
                    && b.replay == replay
                    && (replay != ReasoningReplayPolicy::SignedCurrentTurn || b.turn == turn)
            });
            ContextTransfer {
                target: uuid::Uuid::new_v4().into_bytes(),
                base: base.as_ref().map(|b| b.id),
                keep: base.as_ref().map_or(0, |b| b.keep.min(visible.len())),
                replace_prompt: base.is_none_or(|b| b.prompt_rev != prompt_rev),
                retained: false.into(),
            }
        });
        let input = ContextInput {
            transfer,
            deadline,
            model,
            system,
            tools,
            units: &units,
            budget: ContextBudget {
                max_context: window.map(|w| w.max_context).filter(|&n| n != 0),
                overhead_tokens: overhead,
                reserved_output_tokens: None,
            },
        };
        let plan = builder.build(&input).await?;
        let confirmed = input
            .transfer
            .filter(|t| t.retained.load(Ordering::Relaxed))
            .map(|t| ContextBaseline {
                id: t.target,
                keep: visible.len(),
                prompt_rev,
                replay,
                turn,
            });
        let view = match plan {
            ContextPlan::Preserve => (self.take_messages(), None),
            ContextPlan::Compose { items } => {
                let identity = binding.map_or("embedded", |b| b.provider.as_str());
                let order = validate(&units, items, identity)?;
                let user = turn.map(|i| self.messages[i].id());
                let (messages, edits) = compose(self.take_messages(), order);
                if current_turn_start(&messages).map(|i| messages[i].id()) != user {
                    return Err(InvalidDecision);
                }
                (messages, Some(edits))
            }
        };
        if binding.is_some_and(|b| b.revoked.is_cancelled()) {
            return Err(ModuleError::Cancelled);
        }
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            return Err(ModuleError::Timeout);
        }
        self.context_base = confirmed;
        Ok(view)
    }
}

enum Placement {
    Original {
        index: usize,
        limits: Vec<(usize, usize)>,
    },
    Reference(String),
}

fn validate(
    units: &[ContextUnit<'_>],
    items: Vec<ContextItem>,
    identity: &str,
) -> Result<Vec<Placement>, ModuleError> {
    let index = |id: u64| {
        let i = id
            .checked_sub(units.first().ok_or(InvalidDecision)?.unit_ref)
            .and_then(|i| usize::try_from(i).ok())
            .ok_or(InvalidDecision)?;
        (i < units.len()).then_some(i).ok_or(InvalidDecision)
    };
    let mut seen = vec![false; units.len()];
    let mut fixed = units
        .iter()
        .enumerate()
        .filter_map(|(i, u)| u.required.then_some(i));
    let mut next = fixed.next();
    let mut floor = 0;
    let mut order = Vec::new();
    for item in items {
        match item {
            ContextItem::Use { unit_ref, limits } => {
                let i = index(unit_ref)?;
                if seen[i] || i < floor || next.is_some_and(|n| i > n) {
                    return Err(InvalidDecision);
                }
                seen[i] = true;
                if Some(i) == next {
                    floor = i + 1;
                    next = fixed.next();
                }
                let unit = &units[i];
                let mut limits = limits;
                limits.sort_unstable_by_key(|l| l.result_ref);
                let mut limits = limits.into_iter().peekable();
                for message in unit.messages {
                    let mut changes = Vec::new();
                    if let Message::Assistant { parts, .. } = message.raw {
                        while let Some(&ResultLimit {
                            result_ref,
                            max_tokens,
                        }) = limits.peek()
                        {
                            let Some(part) = result_ref
                                .checked_sub(message.first_part)
                                .and_then(|p| usize::try_from(p).ok())
                            else {
                                return Err(InvalidDecision);
                            };
                            if part >= parts.len() {
                                break;
                            }
                            if max_tokens == 0
                                || changes.last().is_some_and(|&(p, _)| p == part)
                                || !matches!(
                                    &parts[part],
                                    Part::Tool {
                                        state: ToolPartState::Completed {
                                            output: Value::String(_),
                                            ..
                                        },
                                        ..
                                    }
                                )
                            {
                                return Err(InvalidDecision);
                            }
                            changes.push((part, max_tokens));
                            limits.next();
                        }
                    }
                    order.push(Placement::Original {
                        index: message.index,
                        limits: changes,
                    });
                }
                if limits.next().is_some() {
                    return Err(InvalidDecision);
                }
            }
            ContextItem::Inject { text, sources } => {
                if text.trim().is_empty()
                    || next.is_none()
                    || next.is_some_and(|n| units[n].kind == ContextKind::Summary)
                {
                    return Err(InvalidDecision);
                }
                for source in &sources {
                    index(*source)?;
                }
                let attribution = if sources.is_empty() {
                    String::new()
                } else {
                    format!(" (reported sources {sources:?})")
                };
                order.push(Placement::Reference(format!(
                    "[hya] Reference material from {identity}{attribution}:\n{text}"
                )));
            }
        }
    }
    if next.is_some() {
        return Err(InvalidDecision);
    }
    Ok(order)
}

/// Keep omitted messages and original text only. Selected messages move into
/// the request and return here after hooks and feedback have been undone.
pub(crate) struct ContextEdits {
    pub unchanged: usize,
    base: Vec<Message>,
    positions: Vec<Option<usize>>,
    originals: Vec<(usize, usize, String)>,
}

impl ContextEdits {
    pub fn restore(mut self, messages: Vec<Message>) -> Vec<Message> {
        for (message, index) in messages.into_iter().zip(self.positions) {
            if let Some(i) = index {
                self.base[i] = message;
            }
        }
        let mut base = self.base;
        for (i, part, text) in self.originals {
            *result_text(&mut base[i], part) = text;
        }
        base
    }
}

fn result_text(message: &mut Message, index: usize) -> &mut String {
    let Message::Assistant { parts, .. } = message else {
        unreachable!()
    };
    let Part::Tool {
        state:
            ToolPartState::Completed {
                output: Value::String(text),
                ..
            },
        ..
    } = &mut parts[index]
    else {
        unreachable!()
    };
    text
}

fn compose(base: Vec<Message>, order: Vec<Placement>) -> (Vec<Message>, ContextEdits) {
    let mut messages = Vec::with_capacity(order.len());
    let mut edits = ContextEdits {
        unchanged: order.len().min(base.len()),
        base,
        positions: Vec::with_capacity(order.len()),
        originals: Vec::new(),
    };
    for item in order {
        let pos = messages.len();
        match item {
            Placement::Reference(text) => {
                edits.unchanged = edits.unchanged.min(pos);
                edits.positions.push(None);
                messages.push(Message::User {
                    id: MessageId::new(),
                    parts: vec![Part::Text {
                        id: PartId::new(),
                        text,
                    }],
                });
            }
            Placement::Original { index, limits } => {
                let slot = &mut edits.base[index];
                let empty = Message::System {
                    id: slot.id(),
                    content: String::new(),
                };
                let mut message = std::mem::replace(slot, empty);
                if index != pos {
                    edits.unchanged = edits.unchanged.min(pos);
                }
                for (part, max) in limits {
                    let text = result_text(&mut message, part);
                    let accounting = TokenAccounting::default();
                    let tokenizer = accounting.tokenizer();
                    if tokenizer.count_text(text) <= max {
                        continue;
                    }
                    let mut low = 0;
                    let mut high = text.len();
                    while low + 1 < high {
                        let mid = (low + high) / 2;
                        if tokenizer.count_text(&text[..text.floor_char_boundary(mid)]) <= max {
                            low = mid;
                        } else {
                            high = mid;
                        }
                    }
                    let shortened = text[..text.floor_char_boundary(low)].to_owned();
                    edits
                        .originals
                        .push((index, part, std::mem::replace(text, shortened)));
                    edits.unchanged = edits.unchanged.min(pos);
                }
                edits.positions.push(Some(index));
                messages.push(message);
            }
        }
    }
    (messages, edits)
}
