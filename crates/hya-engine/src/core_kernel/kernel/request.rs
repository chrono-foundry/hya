use super::transcript::{
    AGENT, CRITERIA_CHECKPOINT, View, is_completion_check, is_empty_turn_notice,
};
use crate::{
    core_kernel::CoreError,
    provider::{CompletionRequest, ReasoningEffort},
    store::TranscriptChange,
    tool::rewrite::ModelWindow,
};
use hya_domain::domain::{
    AgentName, FinishReason, Message, MessageId, MessageProjection, MessageUsage, ModelRef,
    Part as P, PartId, PartProjection as PP, Projection, Role, TokenUsage, ToolPartState as TS,
    ToolSchema,
    context::{
        REASONING_DEADLINE_NOTICE_PREFIX, ReasoningReplayPolicy, TOOL_RECOVERY_NOTICE_PREFIX,
        ToolImageReplay, current_turn_start, tool_attachment_limit_notice, tool_result_text,
    },
    context_tokens::{CalibratedTokenizer, TokenAccounting, Tokenizer},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionView {
    Json,
    Tables,
}

pub type AttachmentData = HashMap<String, String>;
pub fn request(
    v: &View<'_>,
    sys: &str,
    tools: Vec<ToolSchema>,
    model: &ModelRef,
    agent: &AgentName,
    att: &AttachmentData,
    reasoning: Option<ReasoningEffort>,
) -> CompletionRequest {
    let msgs = projection_to_messages(agent, v.projection, model, att);
    request_with_messages(sys, tools, model, msgs, reasoning)
}
pub fn request_with_messages(
    sys: &str,
    tools: Vec<ToolSchema>,
    model: &ModelRef,
    messages: Vec<Message>,
    reasoning: Option<ReasoningEffort>,
) -> CompletionRequest {
    CompletionRequest {
        tools,
        model: model.clone(),
        system: Some(sys.into()),
        messages,
        temperature: None,
        max_output_tokens: None,
        reasoning,
        headers: Default::default(),
        account_selector: None,
        skip_transient_retry: false,
    }
}
pub fn request_sha256(req: &CompletionRequest) -> Result<String, CoreError> {
    let mut v = serde_json::to_value((&req.system, &req.tools, &req.messages))
        .map_err(|e| CoreError::Invalid(format!("request content: {e}")))?;
    v.sort_all_objects();
    Ok(format!("{:x}", Sha256::digest(v.to_string())))
}
pub fn projection_to_messages(
    agent: &AgentName,
    proj: &Projection,
    model: &ModelRef,
    att: &AttachmentData,
) -> Vec<Message> {
    render_projection(agent, proj, model, att, true)
}

/// Rewriters page by message id and spill parts by (message id, part id).
/// Keep each id addressable as one row even when a model sees multiple batches.
pub(crate) fn projection_to_transcript(
    agent: &AgentName,
    proj: &Projection,
    model: &ModelRef,
    att: &AttachmentData,
) -> Vec<Message> {
    render_projection(agent, proj, model, att, false)
}

struct RenderEnv<'a> {
    agent: &'a AgentName,
    model: &'a ModelRef,
    att: &'a AttachmentData,
    split_batches: bool,
    vis_a: Option<MessageId>,
    marker: Option<&'a MessageProjection>,
    bare: bool,
    a_floor: Option<uuid::Uuid>,
    last_sup: Option<MessageId>,
    recovery_active: bool,
}

#[derive(Default)]
struct SystemRowFlags {
    is_transient: bool,
    is_kn: bool,
    is_sup_candidate: bool,
    was_after_a: bool,
    was_superseded: bool,
}

#[derive(Clone, Copy)]
struct BatchMeta {
    part_end: usize,
    step_starts_idx: usize,
    is_sealed: bool,
    action_entries_end: usize,
    action_budget_remaining: usize,
}

fn render_assistant_suffix(
    r: &MessageProjection,
    env: &RenderEnv<'_>,
    start_part: usize,
    step_starts_offset: usize,
    out: &mut Vec<Message>,
    batches: Option<&mut Vec<BatchMeta>>,
) {
    if sent_parts(r).is_empty() {
        return;
    }
    // One transcript id may span many model requests. Emit the tool
    // batches in their original order, without inventing text between
    // them. Only the tail carries the aggregate usage and image cursor.
    let model = r.served_model().unwrap_or(env.model);
    let mut start = start_part;
    let mut scanned = start_part;
    let boundaries = if env.split_batches {
        r.step_starts.get(step_starts_offset..).unwrap_or(&[])
    } else {
        &[]
    };
    let mut batches = batches;
    for (rel_idx, &end) in boundaries.iter().enumerate() {
        if end <= scanned || end >= r.parts.len() {
            continue;
        }
        let new_parts = &r.parts[scanned..end];
        scanned = end;
        if !new_parts.iter().any(|p| matches!(p, PP::Tool { .. })) {
            continue;
        }
        out.push(Message::Assistant {
            id: r.id,
            agent: env.agent.clone(),
            model: model.clone(),
            parts: map_parts(&r.parts[start..end]),
            finish: Some(FinishReason::ToolCalls),
            tokens: None,
            last_round: None,
            last_step_start: None,
        });
        if let Some(bs) = batches.as_deref_mut() {
            bs.push(BatchMeta {
                part_end: end,
                step_starts_idx: step_starts_offset + rel_idx + 1,
                is_sealed: true,
                action_entries_end: 0,
                action_budget_remaining: 0,
            });
        }
        start = end;
    }
    let last_step_start = r
        .last_step_start
        .filter(|_| env.vis_a == Some(r.id))
        .map(|s| s.saturating_sub(start));
    let current_usage = usage_in_current_context(r, env.marker);
    let usage = r.usage.as_ref().filter(|_| current_usage);
    out.push(Message::Assistant {
        id: r.id,
        agent: env.agent.clone(),
        model: model.clone(),
        parts: map_parts(&r.parts[start..]),
        finish: r.finish,
        // A turn can span many requests before MessageFinished. A partial
        // fold keeps the last round but invalidates the whole-turn total.
        tokens: r
            .tokens
            .or_else(|| usage.map(|u| u.tokens))
            .filter(|_| current_usage && r.folded_parts == 0),
        last_round: usage.map(|u| u.last_round),
        last_step_start,
    });
    if let Some(bs) = batches {
        bs.push(BatchMeta {
            part_end: r.parts.len(),
            step_starts_idx: r.step_starts.len(),
            is_sealed: false,
            action_entries_end: 0,
            action_budget_remaining: 0,
        });
    }
}

fn render_row<'a>(
    r: &'a MessageProjection,
    env: &RenderEnv<'_>,
    user_text: &mut Option<&'a str>,
    out: &mut Vec<Message>,
    batches: Option<&mut Vec<BatchMeta>>,
) -> SystemRowFlags {
    let mut sys_flags = SystemRowFlags::default();
    let msg = match r.role {
        Role::User => {
            *user_text = match r.parts.as_slice() {
                [PP::Text { text, .. }] => Some(text.as_str()),
                _ => None,
            };
            Message::User {
                id: r.id,
                parts: user_parts(r, env.att),
            }
        }
        Role::Assistant => {
            render_assistant_suffix(r, env, r.folded_parts, 0, out, batches);
            return sys_flags;
        }
        Role::System => {
            let text = collect_text(&r.parts);
            sys_flags.is_sup_candidate = is_empty_turn_notice(&text) || is_completion_check(&text);
            let (dl, kn) = (
                env.bare && is_bare_transient(&text),
                is_kernel_notice(&text),
            );
            let updates = text.starts_with("[Execution updates]\n");
            let transient = !updates && (text.starts_with(CRITERIA_CHECKPOINT) || dl || kn);
            let after_a = env.marker.is_none_or(|m| m.id < r.id)
                && env.a_floor.is_some_and(|u| u < r.id.as_uuid());
            let superseded = kn && env.last_sup.is_some_and(|id| id > r.id);
            sys_flags.is_transient = transient;
            sys_flags.is_kn = kn;
            sys_flags.was_after_a = after_a;
            sys_flags.was_superseded = superseded;
            if !env.recovery_active && text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX) {
                return sys_flags;
            }
            if superseded || (transient && !after_a) {
                return sys_flags;
            }
            if dl || kn || updates {
                let mut parts = map_parts(&r.parts);
                if env.split_batches && text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX) {
                    super::recovery::recall(&mut parts, *user_text);
                }
                Message::User { id: r.id, parts }
            } else {
                Message::System {
                    id: r.id,
                    content: text,
                }
            }
        }
    };
    out.push(msg);
    sys_flags
}

fn render_projection(
    agent: &AgentName,
    proj: &Projection,
    model: &ModelRef,
    att: &AttachmentData,
    split_batches: bool,
) -> Vec<Message> {
    let msgs = compacted_messages(proj);
    let is_a = |r: &&MessageProjection| r.role == Role::Assistant;
    let latest_a = proj.session.messages.iter().rfind(is_a);
    let vis_a = msgs.iter().rfind(is_a).map(|r| r.id);
    let marker = head_marker(msgs);
    let bare = agent.as_str() == AGENT && latest_a.is_some_and(|r| r.config_generation.is_none());
    let a_floor = latest_a.map(|a| {
        sent_parts(a)
            .iter()
            .fold(a.id.as_uuid(), |u, p| u.max(p.id().as_uuid()))
    });
    let mut last_sup = None;
    for l in msgs.iter().filter(|l| l.role == Role::System) {
        let t = collect_text(&l.parts);
        if is_empty_turn_notice(&t) || is_completion_check(&t) {
            last_sup = Some(last_sup.map_or(l.id, |m| l.id.max(m)));
        }
    }
    let refused = refused_turns(proj);
    // Check the actual last turn before excluding refusals. Otherwise a
    // trailing recovery notice could recall a different, earlier request.
    let recovery_active = msgs
        .iter()
        .rev()
        .find(|m| m.role != Role::System)
        .is_some_and(|m| m.role == Role::Assistant && m.finish.is_none());
    let env = RenderEnv {
        agent,
        model,
        att,
        split_batches,
        vis_a,
        marker,
        bare,
        a_floor,
        last_sup,
        recovery_active,
    };
    let mut out = Vec::with_capacity(msgs.len());
    let mut user_text = None;
    for r in msgs.iter().filter(|r| !refused.contains(&r.id)) {
        render_row(r, &env, &mut user_text, &mut out, None);
    }
    out
}
fn is_bare_transient(t: &str) -> bool {
    let headless = t.strip_prefix("HEADLESS RUN — ").is_some_and(|r| {
        ["TIME: ", "FINAL ", "clock: "]
            .iter()
            .any(|k| r.starts_with(k))
    });
    headless || is_completion_check(t)
}
fn is_kernel_notice(t: &str) -> bool {
    is_empty_turn_notice(t)
        || t.starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
        || t.starts_with("[hya] Reasoning replay notice:")
        || t.starts_with(REASONING_DEADLINE_NOTICE_PREFIX)
}
pub(super) fn ends_with_transient_notice(messages: &[Message]) -> bool {
    match messages.last() {
        Some(Message::System { content, .. }) => content.starts_with(CRITERIA_CHECKPOINT),
        Some(Message::User { parts, .. }) => {
            let mut t = String::new();
            for p in parts {
                if let P::Text { text, .. } = p {
                    t.push_str(text);
                }
            }
            is_bare_transient(&t) || is_kernel_notice(&t)
        }
        _ => false,
    }
}
/// Messages of the turns the model refused: each refused assistant message and
/// the user prompts it answered. In a steered turn that is its opening prompt,
/// its steer messages, every segment answering them and the execution notices
/// delivered into it, but no other System row (such as the compaction marker)
/// and no row of another turn in between. They
/// stay in the transcript and leave model context, which is what ACP
/// `stopReason: refusal` tells the client.
pub(super) fn refused_turns(proj: &Projection) -> HashSet<MessageId> {
    let (msgs, mut out) = (&proj.session.messages, HashSet::new());
    // `hya.steer` records name the opening prompt (`turnId`) of the turn a
    // steer message, a later assistant segment or an execution notice belongs to.
    let turn_of = |id: MessageId| -> Option<&str> {
        let id = id.to_string();
        let records = proj.extensions.get("hya.steer")?.as_array()?;
        records.iter().find_map(|e| {
            let p = &e["payload"];
            let linked = match e["kind"].as_str() {
                Some("applied") => p["messageId"] == id || p["assistantId"] == id,
                Some("delivered") => p["assistantId"] == id || p["noticeId"] == id,
                _ => false,
            };
            linked.then(|| p["turnId"].as_str()).flatten()
        })
    };
    for (i, m) in msgs.iter().enumerate() {
        if m.role == Role::Assistant && m.finish == Some(FinishReason::Refusal) {
            let prompts: Vec<_> = msgs[..i]
                .iter()
                .rev()
                .take_while(|p| p.role != Role::Assistant)
                .filter(|p| p.role == Role::User)
                .map(|p| p.id)
                .collect();
            let Some(turn) = std::iter::once(m.id)
                .chain(prompts.iter().copied())
                .find_map(turn_of)
            else {
                out.insert(m.id);
                out.extend(prompts);
                continue;
            };
            // An assistant row answers the nearest User row before it.
            let mut answers_turn = false;
            for p in &msgs[..=i] {
                let member = match p.role {
                    Role::User => {
                        answers_turn = p.id.to_string() == turn || turn_of(p.id) == Some(turn);
                        answers_turn
                    }
                    Role::Assistant => answers_turn || turn_of(p.id) == Some(turn),
                    Role::System => turn_of(p.id) == Some(turn),
                };
                if member {
                    out.insert(p.id);
                }
            }
        }
    }
    out
}
pub use super::transcript::compacted_messages;
pub(super) use super::transcript::{collect_text, head_marker, sent_parts};
pub(crate) use super::transcript::{is_marker, usage_in_current_context};
fn str_k<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}
fn user_parts(m: &MessageProjection, att: &AttachmentData) -> Vec<P> {
    let mut parts = map_parts(&m.parts);
    for f in &m.files {
        let (id, media_type, data, filename) = if let Some(a) = RecordedAttachment::from_entry(f) {
            let Some(d) = att.get(&a.blob) else {
                tracing::warn!(blob = %a.blob, name = %a.name, "prompt image blob missing");
                continue;
            };
            (
                a.part.parse().unwrap_or_else(|_| PartId::new()),
                a.mime,
                d.clone(),
                Some(a.name),
            )
        } else {
            let data = str_k(f, "uri").or_else(|| str_k(f, "url"));
            let (Some(mime), Some(d)) = (str_k(f, "mime"), data) else {
                continue;
            };
            if mime.starts_with("text/")
                || mime == "application/x-directory"
                || f.pointer("/source/type").and_then(Value::as_str) == Some("resource")
            {
                continue;
            }
            let name = str_k(f, "name")
                .or_else(|| str_k(f, "filename"))
                .map(str::to_string);
            (PartId::new(), mime.into(), d.into(), name)
        };
        parts.push(P::Media {
            id,
            media_type,
            data,
            filename,
        });
    }
    parts
}
pub fn map_parts(parts: &[PP]) -> Vec<P> {
    parts
        .iter()
        .map(|p| match p {
            PP::Text { id, text } => P::Text {
                id: *id,
                text: text.clone(),
            },
            PP::Reasoning {
                id,
                text,
                provider_data,
                ..
            } => P::Reasoning {
                id: *id,
                text: text.clone(),
                provider_data: provider_data.clone(),
            },
            PP::Tool {
                id,
                call,
                name,
                state,
                eviction_notice,
                provider_data,
            } => {
                let mut state = state.clone();
                if let (TS::Completed { output, .. }, Some(n)) = (&mut state, eviction_notice) {
                    *output = Value::String(n.clone());
                }
                P::Tool {
                    id: *id,
                    call_id: *call,
                    name: name.clone(),
                    state,
                    provider_data: provider_data.clone(),
                }
            }
        })
        .collect()
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedAttachment {
    pub part: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub blob: String,
    pub path: Option<String>,
}
impl RecordedAttachment {
    #[must_use]
    pub fn from_entry(e: &Value) -> Option<Self> {
        (str_k(e, "type") == Some("image_attachment")).then(|| {
            Some(Self {
                part: str_k(e, "part")?.into(),
                name: str_k(e, "name")?.into(),
                mime: str_k(e, "mime")?.into(),
                size: e.get("size").and_then(Value::as_u64).unwrap_or(0),
                blob: str_k(e, "blob")?.into(),
                path: str_k(e, "path").map(str::to_string),
            })
        })?
    }
}
#[derive(Clone, PartialEq, Eq)]
struct RenderGlobals {
    agent: AgentName,
    model: ModelRef,
    actions: Option<ActionView>,
    marker: Option<(MessageId, u64)>,
    bare: bool,
    recovery_active: bool,
    refused: HashSet<MessageId>,
}

struct RowMeta {
    id: MessageId,
    role: Role,
    parts_len: usize,
    files_len: usize,
    folded_parts: usize,
    step_starts: Vec<usize>,
    effective_last_step_start: Option<usize>,
    finish: Option<FinishReason>,
    tokens: Option<TokenUsage>,
    served_model: Option<ModelRef>,
    usage: Option<MessageUsage>,
    context_seq: u64,
    att_hash: u64,
    sys: SystemRowFlags,
    msg_end: usize,
    action_entries_end: usize,
    action_budget_remaining: usize,
    batches: Vec<BatchMeta>,
}

fn value_exact_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            x == y
                && if x.is_f64() || y.is_f64() {
                    x.is_f64()
                        && y.is_f64()
                        && x.as_f64().map(f64::to_bits) == y.as_f64().map(f64::to_bits)
                } else {
                    true
                }
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| value_exact_eq(x, y))
        }
        (Value::Object(xs), Value::Object(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|((kx, vx), (ky, vy))| kx == ky && value_exact_eq(vx, vy))
        }
        _ => false,
    }
}

fn opt_value_exact_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => value_exact_eq(x, y),
        _ => false,
    }
}

fn part_exact_eq(a: &P, b: &P) -> bool {
    match (a, b) {
        (
            P::Reasoning {
                provider_data: pa, ..
            },
            P::Reasoning {
                provider_data: pb, ..
            },
        ) => opt_value_exact_eq(pa.as_ref(), pb.as_ref()),
        (
            P::Tool {
                state: sa,
                provider_data: pa,
                ..
            },
            P::Tool {
                state: sb,
                provider_data: pb,
                ..
            },
        ) => {
            if !opt_value_exact_eq(pa.as_ref(), pb.as_ref()) {
                return false;
            }
            match (sa, sb) {
                (TS::Pending { input: ia }, TS::Pending { input: ib })
                | (TS::Running { input: ia }, TS::Running { input: ib }) => value_exact_eq(ia, ib),
                (
                    TS::Completed {
                        input: ia,
                        output: oa,
                        ..
                    },
                    TS::Completed {
                        input: ib,
                        output: ob,
                        ..
                    },
                ) => value_exact_eq(ia, ib) && value_exact_eq(oa, ob),
                (
                    TS::Error {
                        input: ia,
                        value: va,
                        ..
                    },
                    TS::Error {
                        input: ib,
                        value: vb,
                        ..
                    },
                ) => value_exact_eq(ia, ib) && opt_value_exact_eq(va.as_ref(), vb.as_ref()),
                _ => false,
            }
        }
        _ => true,
    }
}

/// Exact serialized equivalence for cached `Message` reuse.
/// `PartialEq` treats JSON `0.0` and `-0.0` as equal (and ignores `preserve_order`
/// object key order), even though their canonical bytes and token costs differ.
fn messages_exact_eq(a: &Message, b: &Message) -> bool {
    if a != b {
        return false;
    }
    match (a, b) {
        (Message::User { parts: pa, .. }, Message::User { parts: pb, .. })
        | (Message::Assistant { parts: pa, .. }, Message::Assistant { parts: pb, .. }) => {
            pa.len() == pb.len() && pa.iter().zip(pb).all(|(x, y)| part_exact_eq(x, y))
        }
        _ => true,
    }
}

const IMAGE_TOKENS: usize = 5_000;

fn tok_ct(s: &str) -> usize {
    CalibratedTokenizer.count_text(s)
}

fn tok_json(v: &Value) -> usize {
    v.as_str().map_or_else(|| tok_ct(&v.to_string()), tok_ct)
}

fn tok_opt_json(v: Option<&Value>) -> usize {
    v.map_or(0, tok_json)
}

fn measured_reasoning(tokens: Option<TokenUsage>) -> Option<usize> {
    tokens
        .filter(|t| !t.reasoning_unknown && t.reasoning > 0)
        .and_then(|t| usize::try_from(t.reasoning).ok())
}

fn encrypted_reasoning_metadata(data: &Value) -> Option<usize> {
    let fields = data.as_object()?;
    if data.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    if !data
        .get("encrypted_content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    let metadata = fields
        .iter()
        .filter(|(key, _)| *key != "encrypted_content")
        .map(|(key, value)| tok_ct(key) + tok_json(value))
        .sum();
    Some(metadata)
}

fn score_part(part: &P, img: &ToolImageReplay<'_>) -> usize {
    match part {
        P::Reasoning {
            text,
            provider_data,
            ..
        } => tok_ct(text) + tok_opt_json(provider_data.as_ref()),
        P::Text { text, .. } => tok_ct(text),
        P::Media { media_type, .. }
            if media_type
                .get(..6)
                .is_some_and(|p| p.eq_ignore_ascii_case("image/")) =>
        {
            IMAGE_TOKENS
        }
        P::Media { data, .. } => data.len() / 4,
        P::Tool {
            id, name, state, ..
        } => {
            let extra = match state {
                TS::Pending { input } | TS::Running { input } => tok_json(input),
                TS::Completed { input, output, .. } => {
                    let atts: usize = img
                        .attachments(id, output, |_, _| true)
                        .map(|(_, _, n)| n.map_or(IMAGE_TOKENS, |s| tok_ct(&s)))
                        .sum();
                    let lim = tool_attachment_limit_notice(output).map_or(0, tok_ct);
                    tok_json(input) + tok_ct(&tool_result_text(output)) + atts + lim
                }
                TS::Error {
                    input,
                    message,
                    value,
                } => tok_json(input) + tok_ct(message) + tok_opt_json(value.as_ref()),
            };
            tok_ct(name.as_str()) + extra
        }
    }
}

/// Scores a single message's base token cost (treating encrypted `ProviderData`
/// items as raw JSON) and returns `(base_tokens, encrypted_items_totals)` where
/// `encrypted_items_totals` is `Some((sum_raw_json_tokens, sum_metadata_tokens))`
/// across all encrypted reasoning items in an assistant message under `ProviderData`.
fn score_message(
    msg: &Message,
    idx: usize,
    pol: ReasoningReplayPolicy,
    turn: Option<usize>,
    img: &ToolImageReplay<'_>,
) -> (usize, Option<(usize, usize)>) {
    let (parts, track_enc) = match msg {
        Message::System { content, .. } => return (tok_ct(content), None),
        Message::User { parts, .. } => (parts.as_slice(), false),
        Message::Assistant { parts, .. } => {
            (parts.as_slice(), pol == ReasoningReplayPolicy::ProviderData)
        }
    };
    let mut total = 0usize;
    let mut enc_totals: Option<(usize, usize)> = None;
    for part in parts {
        let part_toks = match (part, pol) {
            (P::Reasoning { .. }, pl) if !pl.replays(turn, idx, part) => 0,
            (
                P::Reasoning {
                    provider_data: Some(data),
                    ..
                },
                ReasoningReplayPolicy::ProviderData,
            ) => {
                let raw = tok_json(data);
                if track_enc && let Some(meta) = encrypted_reasoning_metadata(data) {
                    enc_totals = Some(match enc_totals {
                        Some((r, m)) => (r + raw, m + meta),
                        None => (raw, meta),
                    });
                }
                raw
            }
            _ => score_part(part, img),
        };
        total += part_toks;
    }
    (total, enc_totals)
}

fn user_attachments_hash(m: &MessageProjection, att: &AttachmentData) -> u64 {
    if m.role != Role::User || m.files.is_empty() {
        return 0;
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for f in &m.files {
        if let Some(a) = RecordedAttachment::from_entry(f) {
            a.blob.hash(&mut h);
            att.get(&a.blob).hash(&mut h);
        }
    }
    h.finish()
}

#[derive(Clone)]
struct TokenPrefixCache {
    policy: ReasoningReplayPolicy,
    sends_tool_images: bool,
    cumulative_base: Vec<usize>,
    assistant_ids: Vec<Option<MessageId>>,
    group_last_enc: Vec<Option<(usize, usize)>>,
    group_tail_adj: Vec<(usize, usize)>,
    turn_start: Option<usize>,
    last_assistant: Option<usize>,
    #[cfg(test)]
    turn_start_calls: usize,
}

impl TokenPrefixCache {
    fn new(policy: ReasoningReplayPolicy, sends_tool_images: bool) -> Self {
        Self {
            policy,
            sends_tool_images,
            cumulative_base: Vec::new(),
            assistant_ids: Vec::new(),
            group_last_enc: Vec::new(),
            group_tail_adj: Vec::new(),
            turn_start: None,
            last_assistant: None,
            #[cfg(test)]
            turn_start_calls: 0,
        }
    }

    fn truncate(&mut self, limit: usize) {
        if limit >= self.cumulative_base.len() {
            return;
        }
        self.cumulative_base.truncate(limit);
        self.assistant_ids.truncate(limit);
        self.group_last_enc.truncate(limit);
        self.group_tail_adj.truncate(limit);
    }

    fn clamp_for_messages(&mut self, msgs: &[Message]) -> (Option<usize>, Option<usize>) {
        let mut limit = self.cumulative_base.len().min(msgs.len());
        let cur_turn = if self.policy == ReasoningReplayPolicy::SignedCurrentTurn {
            #[cfg(test)]
            {
                self.turn_start_calls += 1;
            }
            current_turn_start(msgs)
        } else {
            None
        };
        if self.policy == ReasoningReplayPolicy::SignedCurrentTurn && cur_turn != self.turn_start {
            limit = match (self.turn_start, cur_turn) {
                (Some(a), Some(b)) => limit.min(a.min(b)),
                _ => 0,
            };
        }
        let cur_last_a = if self.sends_tool_images {
            msgs.iter()
                .rposition(|m| matches!(m, Message::Assistant { .. }))
        } else {
            None
        };
        if self.sends_tool_images && cur_last_a != self.last_assistant {
            limit = match (self.last_assistant, cur_last_a) {
                (Some(a), Some(b)) => limit.min(a.min(b)),
                (Some(a), None) => limit.min(a),
                (None, Some(b)) => limit.min(b),
                (None, None) => limit,
            };
        }
        self.truncate(limit);
        (cur_turn, cur_last_a)
    }
}

#[derive(Default)]
struct RequestHashCache {
    header_rev: Option<u64>,
    header_system: Option<Option<String>>,
    header_hasher: Option<Sha256>,
    msg_bytes: Vec<Box<[u8]>>,
    cumulative_hashers: Vec<Sha256>,
    #[cfg(test)]
    canonicalized_messages: usize,
}

impl RequestHashCache {
    fn truncate(&mut self, prefix: usize) {
        self.msg_bytes.truncate(prefix);
        self.cumulative_hashers.truncate(prefix);
    }

    fn clear(&mut self) {
        self.header_rev = None;
        self.header_system = None;
        self.header_hasher = None;
        self.msg_bytes.clear();
        self.cumulative_hashers.clear();
    }

    fn hash(
        &mut self,
        req: &CompletionRequest,
        prompt_rev: Option<u64>,
        unchanged: usize,
    ) -> Result<String, CoreError> {
        let header_hasher = if prompt_rev.is_some()
            && self.header_rev == prompt_rev
            && self.header_system.as_ref() == Some(&req.system)
            && let Some(h) = &self.header_hasher
        {
            h.clone()
        } else {
            let mut sys_v = serde_json::to_value(&req.system)
                .map_err(|e| CoreError::Invalid(format!("request content: {e}")))?;
            sys_v.sort_all_objects();
            let mut tools_v = serde_json::to_value(&req.tools)
                .map_err(|e| CoreError::Invalid(format!("request content: {e}")))?;
            tools_v.sort_all_objects();
            let mut h = Sha256::new();
            h.update(b"[");
            h.update(sys_v.to_string().as_bytes());
            h.update(b",");
            h.update(tools_v.to_string().as_bytes());
            h.update(b",[");
            if prompt_rev.is_some() {
                self.header_rev = prompt_rev;
                self.header_system = Some(req.system.clone());
                self.header_hasher = Some(h.clone());
                self.cumulative_hashers.clear();
            }
            h
        };

        let valid_bytes = unchanged.min(self.msg_bytes.len()).min(req.messages.len());
        let cum_valid = if prompt_rev.is_some() {
            valid_bytes.min(self.cumulative_hashers.len())
        } else {
            0
        };
        let mut hasher = if cum_valid > 0 {
            self.cumulative_hashers[cum_valid - 1].clone()
        } else {
            header_hasher
        };
        for (i, msg) in req.messages.iter().enumerate().skip(cum_valid) {
            if i > 0 {
                hasher.update(b",");
            }
            if i < valid_bytes {
                hasher.update(&self.msg_bytes[i]);
            } else {
                #[cfg(test)]
                {
                    self.canonicalized_messages += 1;
                }
                let mut mv = serde_json::to_value(msg)
                    .map_err(|e| CoreError::Invalid(format!("request content: {e}")))?;
                mv.sort_all_objects();
                let encoded = mv.to_string();
                hasher.update(encoded.as_bytes());
                if i < unchanged && i == self.msg_bytes.len() {
                    self.msg_bytes.push(encoded.into_bytes().into_boxed_slice());
                }
            }
            if prompt_rev.is_some() && i < unchanged && i == self.cumulative_hashers.len() {
                self.cumulative_hashers.push(hasher.clone());
            }
        }
        hasher.update(b"]]");
        Ok(format!("{:x}", hasher.finalize()))
    }
}

#[derive(Default)]
pub struct RenderedTranscriptCache {
    messages: Vec<Message>,
    seq: Option<u64>,
    unchanged_prefix: usize,
    action_views: ActionViews,
    globals: Option<RenderGlobals>,
    rows: Vec<RowMeta>,
    token_prefixes: Vec<TokenPrefixCache>,
    hash_cache: RequestHashCache,
    #[cfg(test)]
    rendered_rows: usize,
    #[cfg(test)]
    rendered_messages: usize,
}
impl RenderedTranscriptCache {
    pub fn seq(&self) -> Option<u64> {
        self.seq
    }
    pub fn unchanged_prefix(&self) -> usize {
        self.unchanged_prefix
    }
    pub(crate) fn messages(&self) -> &[Message] {
        &self.messages
    }
    pub fn take_messages(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.messages)
    }
    pub fn reclaim_messages(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }
    pub(crate) fn reclaim_tokens(&mut self, est: RequestTokenEstimate) {
        for mut entry in est.prefixes {
            entry.truncate(est.persist_limit);
            if let Some(slot) = self.token_prefixes.iter_mut().find(|e| {
                e.policy == entry.policy && e.sends_tool_images == entry.sends_tool_images
            }) {
                *slot = entry;
            } else {
                self.token_prefixes.push(entry);
            }
        }
    }
    pub fn request_sha256(
        &mut self,
        req: &CompletionRequest,
        prompt_rev: Option<u64>,
        unchanged: usize,
    ) -> Result<String, CoreError> {
        self.hash_cache.hash(req, prompt_rev, unchanged)
    }
    pub fn update(
        &mut self,
        a: &AgentName,
        p: &Projection,
        m: &ModelRef,
        att: &AttachmentData,
        ch: Option<&[TranscriptChange]>,
    ) -> &[Message] {
        self.update_profile(a, p, m, att, ch, None)
    }
    pub(crate) fn update_profile(
        &mut self,
        a: &AgentName,
        p: &Projection,
        m: &ModelRef,
        att: &AttachmentData,
        ch: Option<&[TranscriptChange]>,
        actions: Option<ActionView>,
    ) -> &[Message] {
        let msgs = compacted_messages(p);
        let is_a = |r: &&MessageProjection| r.role == Role::Assistant;
        let latest_a = p.session.messages.iter().rfind(is_a);
        let vis_a = msgs.iter().rfind(is_a).map(|r| r.id);
        let marker = head_marker(msgs);
        let bare = a.as_str() == AGENT && latest_a.is_some_and(|r| r.config_generation.is_none());
        let a_floor = latest_a.map(|la| {
            sent_parts(la)
                .iter()
                .fold(la.id.as_uuid(), |u, part| u.max(part.id().as_uuid()))
        });
        let refused = refused_turns(p);
        let recovery_active = msgs
            .iter()
            .rev()
            .find(|r| r.role != Role::System)
            .is_some_and(|r| r.role == Role::Assistant && r.finish.is_none());
        let next_globals = RenderGlobals {
            agent: a.clone(),
            model: m.clone(),
            actions,
            marker: marker.map(|r| (r.id, r.context_seq)),
            bare,
            recovery_active,
            refused,
        };
        let expected_msgs_len = self.rows.last().map_or(0, |r| r.msg_end);
        let has_extension =
            ch.is_some_and(|cs| cs.iter().any(|c| matches!(c, TranscriptChange::Extension)));
        let full_rebuild = ch.is_none()
            || has_extension
            || self.globals.as_ref() != Some(&next_globals)
            || self.messages.len() != expected_msgs_len;

        let mut dirty_from_ch = msgs.len();
        if !full_rebuild && let Some(changes) = ch {
            for c in changes {
                let id = match c {
                    TranscriptChange::Part(id, _)
                    | TranscriptChange::PartDeleted(id, _)
                    | TranscriptChange::Files(id) => *id,
                    TranscriptChange::Extension => unreachable!("handled by full_rebuild"),
                };
                if let Some(idx) = self.rows.iter().rposition(|r| r.id == id) {
                    dirty_from_ch = dirty_from_ch.min(idx);
                }
            }
        }

        let mut last_sup = None;
        for (i, l) in msgs.iter().enumerate() {
            if l.role != Role::System {
                continue;
            }
            let is_sup = if !full_rebuild
                && i < dirty_from_ch
                && let Some(meta) = self.rows.get(i)
                && meta.id == l.id
                && meta.role == Role::System
                && meta.parts_len == l.parts.len()
            {
                meta.sys.is_sup_candidate
            } else {
                let t = collect_text(&l.parts);
                is_empty_turn_notice(&t) || is_completion_check(&t)
            };
            if is_sup {
                last_sup = Some(last_sup.map_or(l.id, |prev| l.id.max(prev)));
            }
        }

        let dirty_row = if full_rebuild {
            0
        } else {
            let mut dirty = dirty_from_ch.min(self.rows.len()).min(msgs.len());
            for (i, (meta, r)) in self.rows[..dirty].iter().zip(&msgs[..dirty]).enumerate() {
                let eff_last_step = r.last_step_start.filter(|_| vis_a == Some(r.id));
                let sys_changed = r.role == Role::System && {
                    let after_a = marker.is_none_or(|mk| mk.id < r.id)
                        && a_floor.is_some_and(|u| u < r.id.as_uuid());
                    let superseded = meta.sys.is_kn && last_sup.is_some_and(|id| id > r.id);
                    (meta.sys.is_transient && after_a != meta.sys.was_after_a)
                        || (meta.sys.is_kn && superseded != meta.sys.was_superseded)
                };
                if meta.id != r.id
                    || meta.role != r.role
                    || meta.parts_len != r.parts.len()
                    || meta.files_len != r.files.len()
                    || meta.folded_parts != r.folded_parts
                    || meta.step_starts != r.step_starts
                    || meta.effective_last_step_start != eff_last_step
                    || meta.finish != r.finish
                    || meta.tokens != r.tokens
                    || meta.served_model.as_ref() != r.served_model()
                    || meta.usage != r.usage
                    || meta.context_seq != r.context_seq
                    || meta.att_hash != user_attachments_hash(r, att)
                    || sys_changed
                {
                    dirty = i;
                    break;
                }
            }
            dirty
        };

        let msg_prefix = if dirty_row == 0 {
            0
        } else {
            self.rows[dirty_row - 1].msg_end
        };
        let mut action_index = if dirty_row == 0 {
            0
        } else {
            self.rows[dirty_row - 1].action_entries_end
        };
        let mut action_remaining = if dirty_row == 0 {
            ActionViews::BUDGET
        } else {
            self.rows[dirty_row - 1].action_budget_remaining
        };
        if self.action_views.mode != actions {
            self.action_views.entries.clear();
            self.action_views.mode = actions;
            action_index = 0;
            action_remaining = ActionViews::BUDGET;
        }

        // When `dirty_row` is an existing assistant row whose earlier steps are
        // already sealed batches before the earliest mutated part, retain those
        // sealed batches in place and re-render only the dirty suffix batches.
        let mut reused_batches: Vec<BatchMeta> = Vec::new();
        if !full_rebuild
            && let Some(old_meta) = self.rows.get(dirty_row)
            && let Some(r) = msgs.get(dirty_row)
            && old_meta.id == r.id
            && old_meta.role == Role::Assistant
            && r.role == Role::Assistant
            && !next_globals.refused.contains(&r.id)
            && old_meta.folded_parts == r.folded_parts
            && old_meta.served_model.as_ref() == r.served_model()
            && r.parts.len() >= old_meta.parts_len
            && !old_meta.batches.is_empty()
        {
            let mut dirty_part_idx = old_meta.parts_len;
            if let Some(changes) = ch {
                for c in changes {
                    match c {
                        TranscriptChange::Part(mid, pid) if *mid == r.id => {
                            if let Some(pidx) = r.parts.iter().rposition(|p| p.id() == *pid) {
                                dirty_part_idx = dirty_part_idx.min(pidx);
                            } else {
                                dirty_part_idx = 0;
                            }
                        }
                        TranscriptChange::PartDeleted(mid, _) if *mid == r.id => {
                            dirty_part_idx = 0;
                        }
                        _ => {}
                    }
                }
            }
            let mut reuse_count = 0usize;
            for b in &old_meta.batches {
                if !b.is_sealed
                    || b.part_end > dirty_part_idx
                    || b.part_end >= r.parts.len()
                    || r.step_starts.get(..b.step_starts_idx)
                        != old_meta.step_starts.get(..b.step_starts_idx)
                {
                    break;
                }
                reuse_count += 1;
            }
            if reuse_count > 0 {
                reused_batches.extend_from_slice(&old_meta.batches[..reuse_count]);
                let last = &reused_batches[reuse_count - 1];
                action_index = last.action_entries_end;
                action_remaining = last.action_budget_remaining;
            }
        }
        let effective_msg_prefix = msg_prefix + reused_batches.len();

        let old_tail = if full_rebuild {
            self.messages.clear();
            Vec::new()
        } else {
            self.messages.split_off(effective_msg_prefix)
        };
        self.rows.truncate(dirty_row);

        let env = RenderEnv {
            agent: a,
            model: m,
            att,
            split_batches: true,
            vis_a,
            marker,
            bare,
            a_floor,
            last_sup,
            recovery_active,
        };
        let mut user_text = msgs[..dirty_row]
            .iter()
            .rev()
            .find(|r| r.role == Role::User && !next_globals.refused.contains(&r.id))
            .and_then(|r| match r.parts.as_slice() {
                [PP::Text { text, .. }] => Some(text.as_str()),
                _ => None,
            });
        for (offset, r) in msgs[dirty_row..].iter().enumerate() {
            #[cfg(test)]
            {
                self.rendered_rows += 1;
            }
            let start_msg = self.messages.len();
            let mut row_batches = if offset == 0 && !reused_batches.is_empty() {
                std::mem::take(&mut reused_batches)
            } else {
                Vec::new()
            };
            let new_batch_start = row_batches.len();
            let sys = if next_globals.refused.contains(&r.id) {
                SystemRowFlags::default()
            } else if new_batch_start > 0 {
                let last = row_batches[new_batch_start - 1];
                render_assistant_suffix(
                    r,
                    &env,
                    last.part_end,
                    last.step_starts_idx,
                    &mut self.messages,
                    Some(&mut row_batches),
                );
                SystemRowFlags::default()
            } else {
                let batches_opt = (r.role == Role::Assistant).then_some(&mut row_batches);
                render_row(r, &env, &mut user_text, &mut self.messages, batches_opt)
            };
            let end_msg = self.messages.len();
            #[cfg(test)]
            {
                self.rendered_messages += end_msg - start_msg;
            }
            if let Some(mode) = actions
                && start_msg < end_msg
            {
                if r.role == Role::Assistant
                    && row_batches.len() - new_batch_start == end_msg - start_msg
                {
                    for (j, bm) in row_batches[new_batch_start..].iter_mut().enumerate() {
                        let msg_idx = start_msg + j;
                        self.action_views.render_slice(
                            &mut self.messages[msg_idx..=msg_idx],
                            mode,
                            &mut action_index,
                            &mut action_remaining,
                        );
                        bm.action_entries_end = action_index;
                        bm.action_budget_remaining = action_remaining;
                    }
                } else {
                    self.action_views.render_slice(
                        &mut self.messages[start_msg..end_msg],
                        mode,
                        &mut action_index,
                        &mut action_remaining,
                    );
                }
            } else if r.role == Role::Assistant {
                for bm in &mut row_batches[new_batch_start..] {
                    bm.action_entries_end = action_index;
                    bm.action_budget_remaining = action_remaining;
                }
            }
            self.rows.push(RowMeta {
                id: r.id,
                role: r.role,
                parts_len: r.parts.len(),
                files_len: r.files.len(),
                folded_parts: r.folded_parts,
                step_starts: r.step_starts.clone(),
                effective_last_step_start: r.last_step_start.filter(|_| vis_a == Some(r.id)),
                finish: r.finish,
                tokens: r.tokens,
                served_model: r.served_model().cloned(),
                usage: r.usage.clone(),
                context_seq: r.context_seq,
                att_hash: user_attachments_hash(r, att),
                sys,
                msg_end: end_msg,
                action_entries_end: action_index,
                action_budget_remaining: action_remaining,
                batches: row_batches,
            });
        }
        self.action_views.entries.truncate(action_index);

        self.unchanged_prefix = if full_rebuild {
            0
        } else {
            effective_msg_prefix
                + old_tail
                    .iter()
                    .zip(&self.messages[effective_msg_prefix..])
                    .take_while(|(x, y)| messages_exact_eq(x, y))
                    .count()
        };
        for entry in &mut self.token_prefixes {
            entry.truncate(self.unchanged_prefix);
        }
        if full_rebuild {
            self.hash_cache.clear();
        } else {
            self.hash_cache.truncate(self.unchanged_prefix);
        }
        self.globals = Some(next_globals);
        self.seq = Some(p.last_seq);
        &self.messages
    }
    pub fn request_tokens(
        &self,
        req: &CompletionRequest,
        unchanged: Option<usize>,
        overhead: Option<usize>,
    ) -> RequestTokenEstimate {
        let o = overhead.unwrap_or_else(|| {
            TokenAccounting::default().estimate_request(
                &[],
                req.system.as_deref(),
                &req.tools,
                ReasoningReplayPolicy::None,
            )
        });
        let limit = unchanged.map_or(0, |u| u.min(req.messages.len()));
        let prefixes = if limit == 0 {
            Vec::new()
        } else {
            self.token_prefixes
                .iter()
                .cloned()
                .map(|mut e| {
                    e.truncate(limit);
                    e
                })
                .collect()
        };
        RequestTokenEstimate {
            overhead: Some(o),
            cached: Vec::new(),
            prefixes,
            persist_limit: limit,
            #[cfg(test)]
            scored_messages: 0,
        }
    }
}

/// Reuse only large results still present in this transcript. Every entry is
/// exact text, never an id or hash. Compaction never grows a capture, so at
/// most twice the source budget is retained. Hooks see a separate copy.
#[derive(Default)]
struct ActionViews {
    mode: Option<ActionView>,
    entries: Vec<(Box<str>, Box<str>)>,
}

impl ActionViews {
    const MIN_BYTES: usize = 1024;
    const BUDGET: usize = 1024 * 1024;

    #[cfg(test)]
    fn render(&mut self, messages: &mut [Message], mode: Option<ActionView>) {
        if self.mode != mode {
            self.entries.clear();
            self.mode = mode;
        }
        let Some(mode) = mode else { return };
        let mut remaining = Self::BUDGET;
        let mut index = 0;
        self.render_slice(messages, mode, &mut index, &mut remaining);
        self.entries.truncate(index);
    }

    fn render_slice(
        &mut self,
        messages: &mut [Message],
        mode: ActionView,
        index: &mut usize,
        remaining: &mut usize,
    ) {
        for message in messages {
            let Message::Assistant { parts, .. } = message else {
                continue;
            };
            for part in parts {
                let P::Tool {
                    name,
                    state: TS::Completed { output, .. },
                    ..
                } = part
                else {
                    continue;
                };
                if name.as_str() != crate::tool::standard::BASH {
                    continue;
                }
                let Some(text) = action_capture(output) else {
                    continue;
                };
                if !(Self::MIN_BYTES..=*remaining).contains(&text.len()) {
                    compact_json_text(text, mode);
                    continue;
                }
                *remaining -= text.len();
                // A fold, eviction or replacement may change the order. Rebuild
                // the suffix on a mismatch, preserving current output metadata.
                if let Some((source, view)) = self.entries.get(*index)
                    && source.as_ref() == text.as_str()
                {
                    text.clear();
                    text.push_str(view);
                } else {
                    self.entries.truncate(*index);
                    let source = Box::from(text.as_str());
                    compact_json_text(text, mode);
                    self.entries.push((source, Box::from(text.as_str())));
                }
                *index += 1;
            }
        }
    }
}

// Recheck these conditions even if a previous step had identical stdout.
fn action_capture(output: &mut Value) -> Option<&mut String> {
    if output.get("exit_code").and_then(Value::as_i64) != Some(0)
        || output
            .pointer("/metadata/truncated")
            .and_then(Value::as_bool)
            != Some(false)
        || output.get("timed_out").is_some()
    {
        return None;
    }
    let Value::String(text) = output.get_mut("output")? else {
        return None;
    };
    text.trim_start().starts_with(['{', '[']).then_some(text)
}

/// Compact a complete JSON document, never a diagnostic, partial capture,
/// shell transcript or scalar. Re-encoding a Value could reorder keys, fold
/// duplicate keys or round a number. Keep the original lexical tokens.
fn compact_json_text(text: &mut String, mode: ActionView) {
    const END: &str = "\n[exit code: 0]";
    let Some(raw) = text.strip_suffix(END) else {
        return;
    };
    let Ok(document) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    text.truncate(raw.len());
    let (mut quoted, mut escaped) = (false, false);
    text.retain(|c| {
        if escaped {
            escaped = false;
        } else if c == '"' {
            quoted = !quoted;
        } else if !quoted {
            return !matches!(c, ' ' | '\t' | '\r' | '\n');
        } else if c == '\\' {
            escaped = true;
        }
        true
    });
    if matches!(mode, ActionView::Tables)
        && let Some(view) = table_view(text, document)
    {
        *text = view;
    }
    text.push_str(END);
}

const TABLE_VIEW: &str = "[Hya data view: objects with $columns and $rows encode arrays of records. Pair each row with its column names in order.]\n";

/// Only pack repeated fields at the root or one level inside an envelope.
/// Requiring an exact canonical round trip rules out duplicate keys, changed
/// escapes and changes in numeric precision or spelling, including in metadata.
fn table_view(source: &str, mut doc: Value) -> Option<String> {
    if source.len() < 2048
        || source.contains("\"$columns\"")
        || source.contains("\"$rows\"")
        || serde_json::to_string(&doc).ok()? != source
    {
        return None;
    }
    let mut changed = false;
    if let Some(envelope) = doc.as_object_mut() {
        for field in envelope.values_mut() {
            changed |= pack_rows(field);
        }
    } else {
        changed = pack_rows(&mut doc);
    }
    if !changed {
        return None;
    }
    let packed = serde_json::to_string(&doc).ok()?;
    // Include the legend in the savings threshold. Byte savings are a
    // cheap guard against small or sparse tables, not a tokenizer estimate.
    (packed.len() + TABLE_VIEW.len() <= source.len() * 3 / 4)
        .then(|| format!("{TABLE_VIEW}{packed}"))
}

fn pack_rows(field: &mut Value) -> bool {
    let Some(records) = field.as_array_mut() else {
        return false;
    };
    let Some(first) = records.first().and_then(Value::as_object) else {
        return false;
    };
    if records.len() < 8
        || first.len() < 2
        || !records.iter().all(|row| {
            row.as_object().is_some_and(|obj| {
                obj.keys().eq(first.keys()) && obj.values().all(|v| !v.is_array() && !v.is_object())
            })
        })
    {
        return false;
    }
    let columns = first.keys().cloned().map(Value::String).collect();
    for row in records.iter_mut() {
        if let Value::Object(object) = row {
            *row = Value::Array(std::mem::take(object).into_iter().map(|(_, v)| v).collect());
        }
    }
    let mut encoded = serde_json::Map::new();
    encoded.insert("$columns".into(), Value::Array(columns));
    encoded.insert("$rows".into(), Value::Array(std::mem::take(records)));
    *field = Value::Object(encoded);
    true
}
#[derive(Default)]
pub struct RequestTokenEstimate {
    overhead: Option<usize>,
    cached: Vec<(ReasoningReplayPolicy, bool, usize)>,
    prefixes: Vec<TokenPrefixCache>,
    persist_limit: usize,
    #[cfg(test)]
    scored_messages: usize,
}

/// Adapt only a kernel-authored advisory, before hooks see the request.
/// A real user message with the same prefix must never be shortened.
/// Returns the index and original message if the tail was mutated or popped.
pub(crate) fn fit_tool_feedback(
    req: &mut CompletionRequest,
    proj: &Projection,
    w: ModelWindow,
) -> Option<(usize, Message)> {
    let idx = req.messages.len().checked_sub(1)?;
    let Some(Message::User { id, parts }) = req.messages.last() else {
        return None;
    };
    let [P::Text { text, .. }] = parts.as_slice() else {
        return None;
    };
    if !text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX) {
        return None;
    }
    let row = proj.session.messages.iter().rev().find(|m| m.id == *id)?;
    let [PP::Text { text: original, .. }] = row.parts.as_slice() else {
        return None;
    };
    if row.role != Role::System || !text.starts_with(original) {
        return None;
    }
    let saved = req.messages[idx].clone();
    let mut mutated = false;
    // Older signed-reasoning bundles only know the original transient
    // prefixes. Do not let an advisory open a new user turn on that route.
    let mut keep = original.len();
    if w.reasoning_replay == ReasoningReplayPolicy::SignedCurrentTurn
        && let Some(Message::User { parts, .. }) = req.messages.last_mut()
        && let [P::Text { text, .. }] = parts.as_mut_slice()
    {
        let prefix = "[hya] Reasoning replay notice: ";
        text.insert_str(0, prefix);
        keep += prefix.len();
        mutated = true;
    }
    if w.max_context == 0 {
        return mutated.then_some((idx, saved));
    }
    let fits = |r: &CompletionRequest| {
        RequestTokenEstimate::default()
            .estimate(r, w)
            .saturating_add(r.max_output_tokens.unwrap_or(0) as usize)
            <= w.max_context as usize
    };
    if fits(req) {
        return mutated.then_some((idx, saved));
    }
    if let Some(Message::User { parts, .. }) = req.messages.last_mut()
        && let [P::Text { text, .. }] = parts.as_mut_slice()
        && text.len() > keep
    {
        text.truncate(keep);
        if fits(req) {
            return Some((idx, saved));
        }
    }
    req.messages.pop();
    Some((idx, saved))
}

impl RequestTokenEstimate {
    pub fn estimate(&mut self, req: &CompletionRequest, w: ModelWindow) -> usize {
        let (p, img) = (w.reasoning_replay, w.sends_tool_images);
        if let Some(&(_, _, c)) = self.cached.iter().find(|(r, i, _)| *r == p && *i == img) {
            return c;
        }
        let a = TokenAccounting::default().with_tool_images(img);
        let overhead = self
            .overhead
            .unwrap_or_else(|| a.estimate_request(&[], req.system.as_deref(), &req.tools, p));
        let entry_idx = if let Some(idx) = self
            .prefixes
            .iter()
            .position(|e| e.policy == p && e.sends_tool_images == img)
        {
            idx
        } else {
            self.prefixes.push(TokenPrefixCache::new(p, img));
            self.prefixes.len() - 1
        };
        let entry = &mut self.prefixes[entry_idx];
        let (cur_turn, cur_last_a) = entry.clamp_for_messages(&req.messages);
        let start = entry.cumulative_base.len();
        if start < req.messages.len() {
            let img_replay = ToolImageReplay::new(&req.messages, img);
            for (i, msg) in req.messages.iter().enumerate().skip(start) {
                #[cfg(test)]
                {
                    self.scored_messages += 1;
                }
                let cur_id = match msg {
                    Message::Assistant { id, .. } => Some(*id),
                    _ => None,
                };
                let (prev_base, prev_enc) = if i == 0 {
                    (0, None)
                } else {
                    let same_group = cur_id.is_some() && entry.assistant_ids[i - 1] == cur_id;
                    if same_group {
                        (entry.cumulative_base[i - 1], entry.group_last_enc[i - 1])
                    } else {
                        let (sub, add) = entry.group_tail_adj[i - 1];
                        (entry.cumulative_base[i - 1] - sub + add, None)
                    }
                };
                let (msg_base, own_enc) = score_message(msg, i, p, cur_turn, &img_replay);
                let cur_base = prev_base + msg_base;
                let cur_enc = match (prev_enc, own_enc) {
                    (Some((r1, m1)), Some((r2, m2))) => Some((r1 + r2, m1 + m2)),
                    (a, b) => a.or(b),
                };
                let cur_tail_adj = if p == ReasoningReplayPolicy::ProviderData
                    && let Message::Assistant { tokens, .. } = msg
                    && let Some(total) = measured_reasoning(*tokens)
                    && let Some((sum_raw, sum_meta)) = cur_enc
                {
                    (sum_raw, total.saturating_add(sum_meta))
                } else {
                    (0, 0)
                };
                entry.cumulative_base.push(cur_base);
                entry.assistant_ids.push(cur_id);
                entry.group_last_enc.push(cur_enc);
                entry.group_tail_adj.push(cur_tail_adj);
            }
        }
        entry.turn_start = cur_turn;
        entry.last_assistant = cur_last_a;
        let running = if let Some(&base) = entry.cumulative_base.last() {
            let (sub, add) = entry.group_tail_adj.last().copied().unwrap_or((0, 0));
            base - sub + add
        } else {
            0
        };
        let c = overhead + running;
        self.cached.push((p, img, c));
        c
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_domain::domain::context::COMPACT_CONTEXT_MARKER;
    use hya_domain::domain::{
        AgentName, CompactionStrategy, Event, EventSeq, FinishReason, MessageId, Part, SessionId,
        TokenUsage, ToolCallId, ToolName,
    };
    use serde_json::json;

    fn apply_ev(proj: &mut Projection, event: Event) {
        let seq = EventSeq(proj.last_seq + 1);
        proj.apply(&crate::events::envelope(seq, 1, event));
    }

    fn capture(text: &str) -> Value {
        json!({"exit_code":0,"metadata":{"truncated":false},"output":format!("{text}\n[exit code: 0]")})
    }

    fn compact_shell_json(output: &mut Value, mode: ActionView) {
        if let Some(text) = action_capture(output) {
            compact_json_text(text, mode);
        }
    }

    fn long_table() -> Value {
        Value::Array(
            (0..60)
                .map(|i| {
                    json!({
                        "external_reference_code": format!("文  件 \\{i}"),
                        "active_membership": i % 2 == 0,
                        "adjustment_in_minor_units": 9_007_199_254_740_993_u64 + i,
                        "optional_counter": null
                    })
                })
                .collect(),
        )
    }

    #[test]
    fn a_refusal_in_a_steered_segment_excludes_the_whole_prompt_turn() {
        use crate::events::{extension, finished, started};
        let s = SessionId::new();
        let [u0, a0, u1, a1, u2, a2, u3] = [(); 7].map(|()| MessageId::new());
        let steer = |assistant: Value| {
            let payload = json!({"turnId": u1.to_string(), "messageId": u2.to_string(), "assistantId": assistant});
            extension(s, "hya.steer".into(), "applied".into(), payload)
        };
        // The harness names the next segment; a settlement steer names none.
        for record in [steer(json!(a2.to_string())), steer(Value::Null)] {
            let mut p = Projection::default();
            let rows = [
                (u0, Role::User, FinishReason::Stop),
                (a0, Role::Assistant, FinishReason::Stop),
                (u1, Role::User, FinishReason::Stop),
                (a1, Role::Assistant, FinishReason::ToolCalls),
                (u2, Role::User, FinishReason::Stop),
                (a2, Role::Assistant, FinishReason::Refusal),
                (u3, Role::User, FinishReason::Stop),
            ];
            for (id, role, finish) in rows {
                if id == u2 {
                    apply_ev(&mut p, record.clone());
                }
                apply_ev(&mut p, started(s, id, role));
                apply_ev(&mut p, finished(s, id, role, finish));
            }
            assert_eq!(refused_turns(&p), HashSet::from([u1, a1, u2, a2]));
        }
    }

    #[test]
    fn a_steered_refusal_keeps_the_compaction_marker_and_other_turns() {
        use crate::events::{extension, finished, started};
        let s = SessionId::new();
        let [u0, a0, u1, a1, w, aw, mk, u2, a2] = [(); 9].map(|()| MessageId::new());
        let applied = |assistant: Value| {
            let payload = json!({"turnId": u1.to_string(), "messageId": u2.to_string(), "assistantId": assistant});
            extension(s, "hya.steer".into(), "applied".into(), payload)
        };
        let row = |p: &mut Projection, id, role, finish| {
            apply_ev(p, started(s, id, role));
            apply_ev(p, finished(s, id, role, finish));
        };
        // A harness compaction during the steered segment puts its marker
        // between the opener and the refusal.
        let mut p = Projection::default();
        row(&mut p, u0, Role::User, FinishReason::Stop);
        row(&mut p, a0, Role::Assistant, FinishReason::Stop);
        row(&mut p, u1, Role::User, FinishReason::Stop);
        row(&mut p, a1, Role::Assistant, FinishReason::ToolCalls);
        apply_ev(&mut p, applied(json!(a2.to_string())));
        row(&mut p, u2, Role::User, FinishReason::Stop);
        apply_ev(&mut p, started(s, a2, Role::Assistant));
        let summary = format!("{COMPACT_CONTEXT_MARKER}summary");
        for e in super::super::round::system_message_events(s, mk, summary) {
            apply_ev(&mut p, e);
        }
        apply_ev(
            &mut p,
            Event::ContextCompacted {
                session: s,
                message: mk,
                strategy: CompactionStrategy::Rewrite,
                from_message: u0,
                to_message: a1,
                folded_count: 4,
                input_tokens_est: 0,
                threshold: 0,
                step_cut: None,
            },
        );
        apply_ev(
            &mut p,
            finished(s, a2, Role::Assistant, FinishReason::Refusal),
        );
        assert_eq!(refused_turns(&p), HashSet::from([u1, a1, u2, a2]));
        let msgs = projection_to_messages(
            &AgentName::new(super::super::AGENT),
            &p,
            &ModelRef::new("p/m"),
            &AttachmentData::new(),
        );
        assert!(matches!(msgs.as_slice(), [Message::System { id, .. }] if *id == mk));

        // A wake-up turn runs while the prompt settles; the settlement steer
        // that resumes the prompt is appended after it.
        let mut p = Projection::default();
        row(&mut p, u1, Role::User, FinishReason::Stop);
        row(&mut p, a1, Role::Assistant, FinishReason::Stop);
        row(&mut p, w, Role::User, FinishReason::Stop);
        row(&mut p, aw, Role::Assistant, FinishReason::Stop);
        apply_ev(&mut p, applied(Value::Null));
        row(&mut p, u2, Role::User, FinishReason::Stop);
        row(&mut p, a2, Role::Assistant, FinishReason::Refusal);
        assert_eq!(refused_turns(&p), HashSet::from([u1, a1, u2, a2]));
    }

    #[test]
    fn a_steered_refusal_drops_the_execution_notice_delivered_into_it() {
        use crate::events::{extension, finished, started};
        let s = SessionId::new();
        let [u1, a1, u2, a2, n, a3] = [(); 6].map(|()| MessageId::new());
        let record =
            |kind: &str, payload: Value| extension(s, "hya.steer".into(), kind.into(), payload);
        let row = |p: &mut Projection, id, role, finish| {
            apply_ev(p, started(s, id, role));
            apply_ev(p, finished(s, id, role, finish));
        };
        let rendered = |p: &Projection| {
            projection_to_messages(
                &AgentName::new(super::super::AGENT),
                p,
                &ModelRef::new("p/m"),
                &AttachmentData::new(),
            )
        };
        // The harness delivers the notice when it opens the segment `next`,
        // with or without a steer applied before it.
        for steered in [false, true] {
            let mut p = Projection::default();
            row(&mut p, u1, Role::User, FinishReason::Stop);
            row(&mut p, a1, Role::Assistant, FinishReason::ToolCalls);
            let next = if steered {
                let applied = json!({"turnId": u1.to_string(), "messageId": u2.to_string(), "assistantId": a2.to_string()});
                apply_ev(&mut p, record("applied", applied));
                row(&mut p, u2, Role::User, FinishReason::Stop);
                row(&mut p, a2, Role::Assistant, FinishReason::ToolCalls);
                a3
            } else {
                a2
            };
            let delivered = json!({"turnId": u1.to_string(), "assistantId": next.to_string(), "noticeId": n.to_string(), "executionId": "x1"});
            apply_ev(&mut p, record("delivered", delivered));
            let notice = "[Execution updates]\nexecution x1 bash: succeeded\n".to_string();
            for e in super::super::round::system_message_events(s, n, notice) {
                apply_ev(&mut p, e);
            }
            assert!(matches!(rendered(&p).last(), Some(Message::User { id, .. }) if *id == n));
            row(&mut p, next, Role::Assistant, FinishReason::Refusal);
            assert!(refused_turns(&p).contains(&n));
            assert!(rendered(&p).is_empty());
        }
    }

    #[test]
    fn action_table_is_not_enabled_by_plain_actions() {
        let doc = long_table();
        let mut value = capture(&serde_json::to_string_pretty(&doc).unwrap());
        compact_shell_json(&mut value, ActionView::Json);
        assert_eq!(value, capture(&doc.to_string()));
    }

    #[test]
    fn action_table_round_trips_root_and_envelope_in_order() {
        let original = long_table();
        for envelope in [false, true] {
            let doc = if envelope {
                json!({"before":"ref","data":original,"other":[1,2]})
            } else {
                original.clone()
            };
            let raw = doc.to_string();
            let mut value = capture(&serde_json::to_string_pretty(&doc).unwrap());
            compact_shell_json(&mut value, ActionView::Tables);
            let view = value["output"]
                .as_str()
                .unwrap()
                .strip_suffix("\n[exit code: 0]")
                .unwrap();
            assert!(view.len() < raw.len() * 3 / 4);
            let mut decoded: Value =
                serde_json::from_str(view.strip_prefix(TABLE_VIEW).unwrap()).unwrap();
            let packed = if envelope {
                &mut decoded["data"]
            } else {
                &mut decoded
            };
            let keys = packed["$columns"].as_array().unwrap();
            let rows = packed["$rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    let values = row.as_array().unwrap();
                    assert_eq!(values.len(), keys.len());
                    Value::Object(
                        keys.iter()
                            .zip(values)
                            .map(|(k, v)| (k.as_str().unwrap().to_owned(), v.clone()))
                            .collect(),
                    )
                })
                .collect();
            *packed = Value::Array(rows);
            assert_eq!(decoded.to_string(), raw);
            let frozen = value.clone();
            compact_shell_json(&mut value, ActionView::Tables);
            assert_eq!(value, frozen);
        }
    }

    #[test]
    fn action_table_skips_ragged_nested_reordered_and_ambiguous_records() {
        let mut doc = long_table();
        let mut reordered = doc[0].clone();
        let pair = reordered
            .as_object_mut()
            .unwrap()
            .shift_remove("external_reference_code")
            .unwrap();
        reordered["external_reference_code"] = pair;
        for other in [json!(false), json!({"short":1}), reordered, {
            let mut nested = doc[0].clone();
            nested["optional_counter"] = json!([1, 2]);
            nested
        }] {
            doc[47] = other;
            assert!(table_view(&doc.to_string(), doc.clone()).is_none());
        }
        for extra in [
            r#""$columns":1"#,
            r#""$rows":null"#,
            r#""a":0,"a":1"#,
            r#""a":1.20"#,
            r#""a":"\u0061""#,
        ] {
            let source = format!("{{{extra},\"table\":{}}}", long_table());
            let mut value = capture(&source);
            compact_shell_json(&mut value, ActionView::Tables);
            assert_eq!(value, capture(&source));
        }
    }

    #[test]
    fn action_table_skips_short_or_low_gain_arrays_and_partial_outputs() {
        for n in [1, 7, 50] {
            let rows = vec![json!({"k": "x".repeat(450),"v": 1}); n];
            let s = serde_json::to_string(&rows).unwrap();
            assert!(table_view(&s, Value::Array(rows)).is_none());
        }
        let mut value = capture(&long_table().to_string());
        value["metadata"]["truncated"] = json!(true);
        let before = value.clone();
        compact_shell_json(&mut value, ActionView::Tables);
        assert_eq!(value, before);
    }

    #[test]
    fn action_json_keeps_strings_lexical_numbers_escapes_and_order() {
        let source = r#" { "z": "a  b  中文", "a": [ 1.20, -0, 3.22e+5, 9007199254740993 ],
            "z": "quote \" end \\ and \u0020 and \t" } "#;
        let expected = r#"{"z":"a  b  中文","a":[1.20,-0,3.22e+5,9007199254740993],"z":"quote \" end \\ and \u0020 and \t"}"#;
        let mut value = capture(source);
        compact_shell_json(&mut value, ActionView::Tables);
        assert_eq!(value, capture(expected));
        compact_shell_json(&mut value, ActionView::Tables);
        assert_eq!(value, capture(expected));
        let mut list = capture("[\n  {\"id\" : 1 }, false, null ]");
        compact_shell_json(&mut list, ActionView::Json);
        assert_eq!(list, capture(r#"[{"id":1},false,null]"#));
    }

    #[test]
    fn action_json_skips_incomplete_or_non_document_captures() {
        let mut cases = vec![
            capture(r#""just a string""#),
            capture("one two"),
            capture("{ missing }"),
            capture("{ \"v\": 1 }\n{ \"v\": 2 }"),
            capture("{ \"v\": 1 }\nwarning"),
            json!("evicted"),
            json!({}),
        ];
        for (pointer, change) in [
            ("/exit_code", json!(1)),
            ("/exit_code", Value::Null),
            ("/metadata/truncated", json!(true)),
            ("/metadata", Value::Null),
            ("/output", json!("{ \"v\": 1 }")),
            (
                "/output",
                json!("{ \"v\": 1 }\n[exit code: 0]\n[extra note]"),
            ),
        ] {
            let mut v = capture("{ \"v\": 1 }");
            *v.pointer_mut(pointer).unwrap() = change;
            cases.push(v);
        }
        let mut timeout = capture("[ 1, 2 ]");
        timeout["timed_out"] = json!("deadline");
        cases.push(timeout);
        for mut value in cases {
            let unchanged = value.clone();
            compact_shell_json(&mut value, ActionView::Tables);
            assert_eq!(value, unchanged);
        }
    }

    #[test]
    fn action_json_is_scoped_to_rendered_bash_output_and_prefix() {
        let session = SessionId::new();
        let message = MessageId::new();
        let mut p = Projection::default();
        apply_ev(
            &mut p,
            crate::events::started(session, message, Role::Assistant),
        );
        for name in ["bash", "write"] {
            let (part, call) = (PartId::new(), ToolCallId::new());
            apply_ev(
                &mut p,
                Event::ToolCallRequested {
                    session,
                    message,
                    part,
                    call,
                    name: name.into(),
                    input: json!({"command":"a  b"}),
                    provider_data: None,
                },
            );
            apply_ev(
                &mut p,
                Event::ToolResult {
                    session,
                    message,
                    part,
                    call,
                    output: capture("[ 1, 2 ]"),
                    time_ms: 1,
                    authorization: None,
                },
            );
        }
        let (a, m, att) = ("build".into(), "test/model".into(), AttachmentData::new());
        let original = projection_to_messages(&a, &p, &m, &att);
        let mut cache = RenderedTranscriptCache::default();
        let messages = cache.update_profile(&a, &p, &m, &att, None, Some(ActionView::Json));
        let [Message::Assistant { parts, .. }] = messages else {
            unreachable!()
        };
        assert_eq!(parts.len(), 2);
        for (part, expected) in parts.iter().zip(["[1,2]", "[ 1, 2 ]"]) {
            let P::Tool {
                state: TS::Completed { input, output, .. },
                ..
            } = part
            else {
                unreachable!()
            };
            assert_eq!(input["command"], "a  b");
            assert_eq!(output, &capture(expected));
        }
        cache.update_profile(&a, &p, &m, &att, Some(&[]), Some(ActionView::Json));
        assert_eq!(cache.unchanged_prefix(), 1);
        assert_eq!(cache.update(&a, &p, &m, &att, Some(&[])), original);
        assert_eq!(cache.unchanged_prefix(), 0);
    }

    #[test]
    fn action_views_recheck_text_metadata_mode_and_visibility() {
        let session = SessionId::new();
        let message = MessageId::new();
        let mut p = Projection::default();
        apply_ev(
            &mut p,
            crate::events::started(session, message, Role::Assistant),
        );
        let (part, call) = (PartId::new(), ToolCallId::new());
        let raw = serde_json::to_string_pretty(&long_table()).unwrap();
        apply_ev(
            &mut p,
            Event::ToolCallRequested {
                session,
                message,
                part,
                call,
                name: "bash".into(),
                input: json!({}),
                provider_data: None,
            },
        );
        apply_ev(
            &mut p,
            Event::ToolResult {
                session,
                message,
                part,
                call,
                output: capture(&raw),
                time_ms: 1,
                authorization: None,
            },
        );
        let mut views = ActionViews::default();
        let original = projection_to_messages(
            &"build".into(),
            &p,
            &"test/model".into(),
            &AttachmentData::new(),
        );
        fn output(messages: &mut [Message]) -> &mut Value {
            let Message::Assistant { parts, .. } = &mut messages[0] else {
                unreachable!()
            };
            let P::Tool {
                state: TS::Completed { output, .. },
                ..
            } = &mut parts[0]
            else {
                unreachable!()
            };
            output
        }
        let mode = Some(ActionView::Tables);
        let mut first = original.clone();
        views.render(&mut first, mode);
        assert_eq!(views.entries.len(), 1);
        let packed = output(&mut first)["output"].clone();
        assert!(packed.as_str().unwrap().starts_with(TABLE_VIEW));
        output(&mut first)["output"] = json!("hook edit");
        let mut next = original.clone();
        output(&mut next)["other"] = json!(42);
        views.render(&mut next, mode);
        assert_eq!(output(&mut next)["output"], packed);
        assert_eq!(output(&mut next)["other"], 42);

        let mut changed = original.clone();
        let replacement = raw.replace("minor_units", "minor_price");
        *output(&mut changed) = capture(&replacement);
        views.render(&mut changed, mode);
        assert_ne!(output(&mut changed)["output"], packed);
        let mut plain = original.clone();
        views.render(&mut plain, Some(ActionView::Json));
        assert_eq!(*output(&mut plain), capture(&long_table().to_string()));

        for flag in ["truncated", "timeout", "failure"] {
            views.render(&mut original.clone(), mode);
            let mut invalid = original.clone();
            match flag {
                "truncated" => output(&mut invalid)["metadata"]["truncated"] = json!(true),
                "timeout" => output(&mut invalid)["timed_out"] = json!(true),
                _ => output(&mut invalid)["exit_code"] = json!(1),
            }
            let expected = invalid.clone();
            views.render(&mut invalid, mode);
            assert_eq!(invalid, expected);
            assert!(views.entries.is_empty());
        }
        let mut large = original.clone();
        *output(&mut large) = capture(&format!(r#"[ "{}", 2 ]"#, "x".repeat(ActionViews::BUDGET)));
        views.render(&mut large, mode);
        assert!(views.entries.is_empty());
        assert!(
            output(&mut large)["output"]
                .as_str()
                .unwrap()
                .starts_with("[\"")
        );
        views.render(&mut original.clone(), mode);
        views.render(&mut [], None);
        assert!(views.entries.is_empty());
    }

    #[test]
    fn only_the_current_provider_view_can_quote_a_short_visible_request() {
        use super::super::recovery::{
            fixtures::{error, project},
            notice,
        };
        const RECALL: &str = " Recheck the original command contract.";
        use super::super::round::system_message_events;
        use hya_domain::domain::{Message, Part as P, PartProjection as Part};
        let session = SessionId::new();
        let (mut p, m) = project(vec![vec![error()]]);
        let mut user = p.session.messages[0].clone();
        user.id = MessageId::new();
        user.role = Role::User;
        user.step_starts.clear();
        user.parts = vec![Part::Text {
            id: PartId::new(),
            text: "Use python3 service.py get EXAMPLE".into(),
        }];
        p.session.messages.insert(0, user);
        let hint = notice(&p, m, &[]).unwrap();
        assert!(hint.ends_with(RECALL));
        assert!(!hint.contains("EXAMPLE"));
        for event in system_message_events(session, MessageId::new(), hint) {
            p.apply(&crate::events::envelope(EventSeq(p.last_seq + 1), 2, event));
        }
        let args = (
            &"build".into(),
            &"test/model".into(),
            &AttachmentData::new(),
        );
        let quoted = |view: Vec<Message>| {
            matches!(view.last(),Some(Message::User { parts, .. }) if matches!(
                parts.as_slice(), [P::Text { text, .. }] if text.contains("EXAMPLE") && text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
            ))
        };
        assert!(quoted(projection_to_messages(args.0, &p, args.1, args.2)));
        assert!(!quoted(projection_to_transcript(
            args.0, &p, args.1, args.2
        )));
        for finish in [
            hya_domain::domain::FinishReason::Refusal,
            hya_domain::domain::FinishReason::Stop,
        ] {
            let mut closed = p.clone();
            closed.session.messages[1].finish = Some(finish);
            let view = projection_to_messages(args.0, &closed, args.1, args.2);
            assert!(
                view.iter()
                    .all(|row| !matches!(row, Message::User { parts, .. }
                if matches!(parts.as_slice(), [P::Text { text, .. }]
                    if text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX))))
            );
        }
        let mut redirected = p.clone();
        let mut next = redirected.session.messages[0].clone();
        next.id = MessageId::new();
        redirected.session.messages.insert(2, next);
        assert!(notice(&redirected, m, &[]).is_none());
        assert!(!quoted(projection_to_messages(
            args.0,
            &redirected,
            args.1,
            args.2
        )));
        p.session.messages[1].parts.push(error());
        assert_eq!(projection_to_messages(args.0, &p, args.1, args.2).len(), 2);
        p.session.messages[0].parts = vec![Part::Text {
            id: PartId::new(),
            text: format!("python3 service.py {}", "x".repeat(4096)),
        }];
        assert!(!notice(&p, m, &[]).unwrap().ends_with(RECALL));
    }

    #[test]
    fn optional_advice_preserves_window_signed_turns_and_real_user_messages() {
        let session = SessionId::new();
        let id = MessageId::new();
        let mut p = Projection::default();
        let notice = format!("{TOOL_RECOVERY_NOTICE_PREFIX} Check the interface.");
        for event in super::super::round::system_message_events(session, id, notice.clone()) {
            apply_ev(&mut p, event);
        }
        let mut w = ModelWindow {
            max_context: 0,
            usage_reporting: false,
            reasoning_replay: ReasoningReplayPolicy::SignedCurrentTurn,
            sends_tool_images: false,
        };
        let mut req = request_with_messages(
            "system",
            vec![],
            &"test".into(),
            vec![Message::User {
                id,
                parts: map_parts(&p.session.messages[0].parts),
            }],
            None,
        );
        let extra = "Ab42".repeat(900);
        let mut signed = req.clone();
        fit_tool_feedback(&mut signed, &p, w);
        assert!(
            matches!(signed.messages.last(), Some(Message::User { parts, .. })
            if matches!(parts.as_slice(), [P::Text {text, ..}]
                if text.starts_with("[hya] Reasoning replay notice: ") && text.ends_with(&notice)))
        );
        w.reasoning_replay = ReasoningReplayPolicy::None;
        w.max_context = RequestTokenEstimate::default().estimate(&req, w) as u32;
        let original = req.messages.clone();
        if let Message::User { parts, .. } = &mut req.messages[0]
            && let [P::Text { text, .. }] = parts.as_mut_slice()
        {
            text.push_str(&extra);
        }
        let with_quote = req.messages.clone();
        fit_tool_feedback(&mut req, &p, w);
        assert_eq!(req.messages, original);
        req.max_output_tokens = Some(1);
        fit_tool_feedback(&mut req, &p, w);
        assert!(req.messages.is_empty());
        p.session.messages[0].role = Role::User;
        req.messages.clone_from(&with_quote);
        fit_tool_feedback(&mut req, &p, w);
        assert_eq!(req.messages, with_quote);
    }

    #[test]
    fn serial_steps_keep_real_batches_after_retry_and_folding() {
        let session = SessionId::new();
        let message = MessageId::new();
        let mut p = Projection::default();
        apply_ev(
            &mut p,
            crate::events::started(session, message, Role::Assistant),
        );
        let mut ids = vec![];
        for (step, count) in [1, 1, 3, 1].into_iter().enumerate() {
            apply_ev(
                &mut p,
                crate::events::step_started(session, message, step as u32),
            );
            for _ in 0..count {
                let part = PartId::new();
                let call = ToolCallId::new();
                apply_ev(
                    &mut p,
                    Event::ToolCallRequested {
                        session,
                        message,
                        part,
                        call,
                        name: "read".into(),
                        input: json!({}),
                        provider_data: None,
                    },
                );
                if step == 1 {
                    apply_ev(&mut p, crate::events::part_deleted(session, message, part));
                } else {
                    ids.push(call);
                    apply_ev(
                        &mut p,
                        Event::ToolResult {
                            session,
                            message,
                            part,
                            call,
                            output: json!({"output":"ok"}),
                            time_ms: 1,
                            authorization: None,
                        },
                    );
                }
            }
        }
        let render = |p: &Projection| {
            projection_to_messages(
                &"build".into(),
                p,
                &"test/model".into(),
                &AttachmentData::new(),
            )
        };
        let groups = |p: &Projection| {
            render(p)
                .into_iter()
                .map(|msg| {
                    let Message::Assistant { parts, .. } = msg else {
                        unreachable!()
                    };
                    parts
                        .into_iter()
                        .map(|part| {
                            let P::Tool { call_id, .. } = part else {
                                unreachable!()
                            };
                            call_id
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let usage = TokenUsage {
            input: 12,
            ..Default::default()
        };
        let check_transcript = |p: &Projection, folded: usize| {
            let transcript = projection_to_transcript(
                &"build".into(),
                p,
                &"test/model".into(),
                &AttachmentData::new(),
            );
            let [
                Message::Assistant {
                    id,
                    parts,
                    last_step_start,
                    tokens,
                    ..
                },
            ] = transcript.as_slice()
            else {
                panic!("rewrite transcript must have a single addressable row");
            };
            assert_eq!(*id, message);
            assert_eq!(*last_step_start, Some(4 - folded));
            assert_eq!(*tokens, (folded == 0).then_some(usage));
            // A spill of the last tool must resolve within that same row.
            assert_eq!(*parts, map_parts(&p.session.messages[0].parts[folded..]));
        };
        p.session.messages[0].tokens = Some(usage);
        check_transcript(&p, 0);
        assert_eq!(p.session.messages[0].step_starts, [0, 1, 1, 4]);
        assert_eq!(
            groups(&p),
            [ids[..1].to_vec(), ids[1..4].to_vec(), ids[4..].to_vec()]
        );
        let msgs = render(&p);
        assert!(matches!(
            msgs[0],
            Message::Assistant {
                tokens: None,
                last_step_start: None,
                ..
            }
        ));
        assert!(
            matches!(msgs[2], Message::Assistant { tokens: Some(t), last_step_start: Some(0), .. } if t == usage)
        );
        p.session.messages[0].folded_parts = 1;
        check_transcript(&p, 1);
        assert_eq!(groups(&p), [ids[1..4].to_vec(), ids[4..].to_vec()]);
        assert!(matches!(
            render(&p).last(),
            Some(Message::Assistant {
                tokens: None,
                last_step_start: Some(0),
                ..
            })
        ));
        p.session.messages[0].step_starts.clear();
        assert_eq!(groups(&p), [ids[1..].to_vec()]);
    }

    #[test]
    fn request_sha256_sorts_object_keys_recursively_and_ignores_non_digest_fields() {
        let mut req = request_with_messages(
            "sys",
            vec![crate::tool_schema::tool(
                "t",
                "d",
                json!({"z": 1, "a": {"y": 2, "b": [3, 1]}}),
            )],
            &ModelRef::new("p/m1"),
            vec![Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "hi \"\\\n\u{0001} 🦀".into(),
                }],
            }],
            Some(ReasoningEffort::High),
        );
        let d1 = request_sha256(&req).unwrap();
        req.model = ModelRef::new("p/m2");
        req.temperature = Some(0.5);
        assert_eq!(d1, request_sha256(&req).unwrap());
        req.tools[0].input_schema = json!({"a": {"b": [3, 1], "y": 2}, "z": 1});
        assert_eq!(d1, request_sha256(&req).unwrap());
    }

    #[test]
    fn projection_to_messages_handles_compaction_transient_notices_and_attachments() {
        let session = SessionId::new();
        let mut proj = Projection::default();
        let (u1, p_att) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
        apply_ev(
            &mut proj,
            Event::UserPromptContextRecorded {
                session,
                message: u1,
                agents: vec![],
                files: vec![
                    json!({"type": "image_attachment", "part": p_att.to_string(), "name": "a.png", "mime": "image/png", "size": 4, "blob": "h1"}),
                    json!({"mime": "text/plain", "uri": "file:///a.txt"}),
                ],
            },
        );
        apply_ev(
            &mut proj,
            crate::events::text_start(session, u1, PartId::new()),
        );
        let (m1, mp) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, m1, Role::System));
        apply_ev(&mut proj, crate::events::text_start(session, m1, mp));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, m1, mp, format!("{COMPACT_CONTEXT_MARKER}summary")),
        );
        apply_ev(
            &mut proj,
            Event::ContextCompacted {
                session,
                message: m1,
                strategy: CompactionStrategy::Rewrite,
                from_message: u1,
                to_message: u1,
                folded_count: 1,
                input_tokens_est: 0,
                threshold: 0,
                step_cut: None,
            },
        );
        let (a1, ap) = (MessageId::new(), PartId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, a1, Role::Assistant),
        );
        apply_ev(
            &mut proj,
            Event::ToolCallRequested {
                session,
                message: a1,
                part: ap,
                call: ToolCallId::new(),
                name: ToolName::new("read"),
                input: json!({}),
                provider_data: None,
            },
        );
        let (notice, np) = (MessageId::new(), PartId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, notice, Role::System),
        );
        apply_ev(&mut proj, crate::events::text_start(session, notice, np));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, notice, np, super::super::COMPLETION_CHECK.into()),
        );

        let msgs = projection_to_messages(
            &AgentName::new(super::super::AGENT),
            &proj,
            &ModelRef::new("p/m"),
            &AttachmentData::new(),
        );
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[0], Message::System { id, .. } if id == m1));
        assert!(matches!(msgs[2], Message::User { id, .. } if id == notice));
        assert!(ends_with_transient_notice(&msgs));
        let att = RecordedAttachment::from_entry(&proj.session.messages[0].files[0]).unwrap();
        assert_eq!(att.blob, "h1");
        assert!(RecordedAttachment::from_entry(&proj.session.messages[0].files[1]).is_none());
    }

    #[test]
    fn transcript_cache_tracks_unchanged_prefix_and_estimates_tokens() {
        let session = SessionId::new();
        let mut proj = Projection::default();
        let (u1, up) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
        apply_ev(&mut proj, crate::events::text_start(session, u1, up));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u1, up, "hello world".into()),
        );
        let (agent, model, att) = (
            AgentName::new("build"),
            ModelRef::new("p/m"),
            AttachmentData::new(),
        );
        let mut cache = RenderedTranscriptCache::default();
        assert_eq!(cache.update(&agent, &proj, &model, &att, None).len(), 1);
        assert_eq!(cache.unchanged_prefix(), 0);
        assert_eq!(cache.seq(), Some(proj.last_seq));

        let (a1, ap) = (MessageId::new(), PartId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, a1, Role::Assistant),
        );
        apply_ev(&mut proj, crate::events::text_start(session, a1, ap));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, a1, ap, "reply".into()),
        );
        apply_ev(
            &mut proj,
            Event::MessageFinished {
                session,
                message: a1,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: Some(TokenUsage {
                    input: 10,
                    output: 5,
                    ..Default::default()
                }),
                cause: None,
            },
        );
        assert_eq!(
            cache.update(&agent, &proj, &model, &att, Some(&[])).len(),
            2
        );
        assert_eq!(cache.unchanged_prefix(), 1);

        let msgs = cache.take_messages();
        let req = request_with_messages("sys", vec![], &model, msgs, None);
        let mut est = cache.request_tokens(&req, Some(1), None);
        let w = ModelWindow {
            max_context: 1000,
            usage_reporting: false,
            reasoning_replay: ReasoningReplayPolicy::None,
            sends_tool_images: false,
        };
        assert!(est.estimate(&req, w) > 0);
        assert_eq!(
            cache.request_sha256(&req, Some(1), 1).unwrap(),
            request_sha256(&req).unwrap()
        );
        cache.reclaim_messages(req.messages);
        assert_eq!(cache.messages().len(), 2);
    }

    #[test]
    fn execution_updates_system_record_is_delivered_as_nonprivileged_user_message() {
        let session = SessionId::new();
        let mut proj = Projection::default();
        let (u1, up) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
        apply_ev(&mut proj, crate::events::text_start(session, u1, up));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u1, up, "hi".into()),
        );
        let (notice, np) = (MessageId::new(), PartId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, notice, Role::System),
        );
        apply_ev(&mut proj, crate::events::text_start(session, notice, np));
        apply_ev(
            &mut proj,
            crate::events::text_delta(
                session,
                notice,
                np,
                "[Execution updates]\nexecution E1 succeeded".into(),
            ),
        );
        let msgs = projection_to_messages(
            &AgentName::new(super::super::AGENT),
            &proj,
            &ModelRef::new("p/m"),
            &AttachmentData::new(),
        );
        assert_eq!(msgs.len(), 2);
        assert!(matches!(&msgs[1], Message::User { id, .. } if *id == notice));
        assert!(!ends_with_transient_notice(&msgs));
    }

    #[allow(clippy::too_many_arguments)]
    fn assert_cache_matches_full(
        cache: &mut RenderedTranscriptCache,
        agent: &AgentName,
        proj: &Projection,
        model: &ModelRef,
        att: &AttachmentData,
        ch: Option<&[TranscriptChange]>,
        actions: Option<ActionView>,
        sys: &str,
        tools: &[ToolSchema],
        prompt_rev: Option<u64>,
        windows: &[ModelWindow],
    ) {
        let mut expected_msgs = projection_to_messages(agent, proj, model, att);
        let mut av = ActionViews::default();
        av.render(&mut expected_msgs, actions);

        let actual_msgs = cache.update_profile(agent, proj, model, att, ch, actions);
        assert_eq!(actual_msgs, expected_msgs.as_slice());

        let msgs = cache.take_messages();
        let req = request_with_messages(sys, tools.to_vec(), model, msgs, None);
        let unchanged = req.messages.len();
        let mut est = cache.request_tokens(&req, Some(unchanged), None);
        for &w in windows {
            let expected_toks = TokenAccounting::default()
                .with_tool_images(w.sends_tool_images)
                .estimate_request(
                    &req.messages,
                    req.system.as_deref(),
                    &req.tools,
                    w.reasoning_replay,
                );
            assert_eq!(
                est.estimate(&req, w),
                expected_toks,
                "token mismatch for policy={:?}, sends_tool_images={}",
                w.reasoning_replay,
                w.sends_tool_images
            );
        }
        let cached_sha = cache.request_sha256(&req, prompt_rev, unchanged).unwrap();
        let full_sha = request_sha256(&req).unwrap();
        assert_eq!(cached_sha, full_sha);
        cache.reclaim_messages(req.messages);
        cache.reclaim_tokens(est);
    }

    fn all_windows() -> Vec<ModelWindow> {
        let mut out = Vec::new();
        for reasoning_replay in [
            ReasoningReplayPolicy::None,
            ReasoningReplayPolicy::ProviderData,
            ReasoningReplayPolicy::SignedCurrentTurn,
            ReasoningReplayPolicy::ReasoningContent,
            ReasoningReplayPolicy::GoogleThought,
        ] {
            for sends_tool_images in [false, true] {
                out.push(ModelWindow {
                    max_context: 128_000,
                    usage_reporting: true,
                    reasoning_replay,
                    sends_tool_images,
                });
            }
        }
        out
    }

    #[test]
    fn incremental_cache_matches_full_recompute_across_mutations_and_policies() {
        let session = SessionId::new();
        let mut proj = Projection::default();
        let agent = AgentName::new("build");
        let model = ModelRef::new("p/m");
        let mut att = AttachmentData::new();
        let tools = vec![ToolSchema {
            name: ToolName::new("bash"),
            description: "run shell".into(),
            input_schema: json!({"z": 1, "a": {"b": [1, 2], "c": true}}),
            output_schema: None,
        }];
        let windows = all_windows();
        let mut cache = RenderedTranscriptCache::default();

        // 1. Initial user message with image attachment (ch = None -> full rebuild)
        let (u1, up1, patt1) = (MessageId::new(), PartId::new(), PartId::new());
        att.insert("blob1".into(), "iVBORw0KGgo=".into());
        apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
        apply_ev(&mut proj, crate::events::text_start(session, u1, up1));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u1, up1, "first prompt".into()),
        );
        apply_ev(
            &mut proj,
            Event::UserPromptContextRecorded {
                session,
                message: u1,
                agents: vec![],
                files: vec![
                    json!({"type": "image_attachment", "part": patt1.to_string(), "name": "a.png", "mime": "image/png", "size": 8, "blob": "blob1"}),
                ],
            },
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            None,
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 0);

        // 2. Assistant with split batches, encrypted ProviderData reasoning, signed thinking, and tool image
        let (a1, ar1, at1, at2) = (
            MessageId::new(),
            PartId::new(),
            PartId::new(),
            PartId::new(),
        );
        let (c1, c2) = (ToolCallId::new(), ToolCallId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, a1, Role::Assistant),
        );
        apply_ev(
            &mut proj,
            Event::StepStarted {
                session,
                message: a1,
                step: 1,
                view: None,
            },
        );
        apply_ev(
            &mut proj,
            Event::ReasoningStart {
                session,
                message: a1,
                part: ar1,
                reason: None,
            },
        );
        apply_ev(
            &mut proj,
            Event::ReasoningEnd {
                session,
                message: a1,
                part: ar1,
                provider_data: Some(json!({
                    "type": "reasoning",
                    "encrypted_content": "enc-payload-1",
                    "summary": [{"text": "step 1"}]
                })),
            },
        );
        apply_ev(
            &mut proj,
            Event::ToolCallRequested {
                session,
                message: a1,
                part: at1,
                call: c1,
                name: ToolName::new("bash"),
                input: json!({"command": "echo json"}),
                provider_data: None,
            },
        );
        let raw_table = serde_json::to_string_pretty(&long_table()).unwrap();
        apply_ev(
            &mut proj,
            Event::ToolResult {
                session,
                message: a1,
                part: at1,
                call: c1,
                output: capture(&raw_table),
                time_ms: 1,
                authorization: None,
            },
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[
                TranscriptChange::Part(a1, ar1),
                TranscriptChange::Part(a1, at1),
            ]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        // recovery_active transitioned from false (User only) to true (active Assistant) -> full rebuild
        assert_eq!(cache.unchanged_prefix(), 0);

        // 2b. Another part delta on the active assistant keeps recovery_active = true -> incremental update
        let at1_extra = PartId::new();
        apply_ev(&mut proj, crate::events::text_start(session, a1, at1_extra));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, a1, at1_extra, "working...".into()),
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[TranscriptChange::Part(a1, at1_extra)]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 1);

        // 3. Second step on same assistant message (creates split batch!) + tool image + MessageFinished
        apply_ev(
            &mut proj,
            Event::StepStarted {
                session,
                message: a1,
                step: 2,
                view: None,
            },
        );
        let ar2 = PartId::new();
        apply_ev(
            &mut proj,
            Event::ReasoningStart {
                session,
                message: a1,
                part: ar2,
                reason: None,
            },
        );
        apply_ev(
            &mut proj,
            Event::ReasoningEnd {
                session,
                message: a1,
                part: ar2,
                provider_data: Some(json!({
                    "type": "thinking",
                    "signature": "sig-123",
                    "thinking": "careful analysis"
                })),
            },
        );
        apply_ev(
            &mut proj,
            Event::ToolCallRequested {
                session,
                message: a1,
                part: at2,
                call: c2,
                name: ToolName::new("read"),
                input: json!({"path": "img.png"}),
                provider_data: None,
            },
        );
        apply_ev(
            &mut proj,
            Event::ToolResult {
                session,
                message: a1,
                part: at2,
                call: c2,
                output: json!({
                    "output": "read image",
                    "attachments": [{"mime": "image/png", "data": "AAAA"}]
                }),
                time_ms: 2,
                authorization: None,
            },
        );
        apply_ev(
            &mut proj,
            Event::MessageFinished {
                session,
                message: a1,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: Some(TokenUsage {
                    input: 100,
                    output: 50,
                    reasoning: 420,
                    ..Default::default()
                }),
                cause: None,
            },
        );
        // Pass empty ch to verify metadata drift (step_starts, parts_len, finish, tokens) is caught!
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        // u1 is unchanged; a1 split into 2 messages where batch0 matches old a1's parts? No, old a1 had finish: None, now ToolCalls.
        assert_eq!(cache.messages().len(), 3);

        // 4. New user turn shifts SignedCurrentTurn current_turn_start!
        let (u2, up2) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, u2, Role::User));
        apply_ev(&mut proj, crate::events::text_start(session, u2, up2));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u2, up2, "second turn".into()),
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 3);

        // 5. New assistant message shifts vis_a and sends_tool_images last assistant!
        let (a2, ap2) = (MessageId::new(), PartId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, a2, Role::Assistant),
        );
        apply_ev(&mut proj, crate::events::text_start(session, a2, ap2));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, a2, ap2, "second reply".into()),
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[TranscriptChange::Part(a2, ap2)]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );

        // 6. Part edit in middle (u1) and PartDeleted
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u1, up1, " edited".into()),
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[TranscriptChange::Part(u1, up1)]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 0);

        let extra_part = PartId::new();
        apply_ev(
            &mut proj,
            crate::events::text_start(session, a2, extra_part),
        );
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, a2, extra_part, "temp".into()),
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[TranscriptChange::Part(a2, extra_part)]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        apply_ev(
            &mut proj,
            Event::PartDeleted {
                session,
                message: a2,
                part: extra_part,
            },
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[TranscriptChange::PartDeleted(a2, extra_part)]),
            Some(ActionView::Tables),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );

        // 7. ActionView toggle (Tables -> Json -> None)
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            Some(ActionView::Json),
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 0);
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            None,
            "sys-v1",
            &tools,
            Some(1),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 0);

        // 8. System prompt change with same prompt_rev and with prompt_rev = None
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            None,
            "sys-v2-hooked",
            &tools,
            Some(1),
            &windows,
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            None,
            "sys-v2-hooked",
            &tools,
            None,
            &windows,
        );

        // 9. Extension change triggers full rebuild with unchanged_prefix = 0
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[TranscriptChange::Extension]),
            None,
            "sys-v1",
            &tools,
            Some(2),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 0);

        // 10. ContextCompacted marker changes global compaction marker -> full rebuild
        let (mk, mkp) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, mk, Role::System));
        apply_ev(&mut proj, crate::events::text_start(session, mk, mkp));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, mk, mkp, format!("{COMPACT_CONTEXT_MARKER}sum")),
        );
        apply_ev(
            &mut proj,
            Event::ContextCompacted {
                session,
                message: mk,
                strategy: CompactionStrategy::Rewrite,
                from_message: u1,
                to_message: a2,
                folded_count: 4,
                input_tokens_est: 0,
                threshold: 0,
                step_cut: None,
            },
        );
        assert_cache_matches_full(
            &mut cache,
            &agent,
            &proj,
            &model,
            &att,
            Some(&[]),
            None,
            "sys-v1",
            &tools,
            Some(2),
            &windows,
        );
        assert_eq!(cache.unchanged_prefix(), 0);
        assert_eq!(cache.messages().len(), 1);
    }

    #[test]
    fn multi_round_incremental_cache_scales_linearly_across_120_rounds() {
        const ROUNDS: usize = 120;
        let session = SessionId::new();
        let mut proj = Projection::default();
        let agent = AgentName::new("build");
        let model = ModelRef::new("p/m");
        let att = AttachmentData::new();
        let tools = vec![ToolSchema {
            name: ToolName::new("bash"),
            description: "execute shell command".into(),
            input_schema: json!({"type": "object", "properties": {"command": {"type": "string"}}}),
            output_schema: None,
        }];
        let w = ModelWindow {
            max_context: 200_000,
            usage_reporting: true,
            reasoning_replay: ReasoningReplayPolicy::ProviderData,
            sends_tool_images: true,
        };
        let mut cache = RenderedTranscriptCache::default();
        let mut total_scored = 0usize;

        let inc_start = std::time::Instant::now();
        for r in 0..ROUNDS {
            let (u, up) = (MessageId::new(), PartId::new());
            apply_ev(&mut proj, crate::events::started(session, u, Role::User));
            apply_ev(&mut proj, crate::events::text_start(session, u, up));
            apply_ev(
                &mut proj,
                crate::events::text_delta(
                    session,
                    u,
                    up,
                    format!("round {r}: {}", "payload ".repeat(20)),
                ),
            );
            let (a, ap) = (MessageId::new(), PartId::new());
            apply_ev(
                &mut proj,
                crate::events::started(session, a, Role::Assistant),
            );
            apply_ev(&mut proj, crate::events::text_start(session, a, ap));
            apply_ev(
                &mut proj,
                crate::events::text_delta(
                    session,
                    a,
                    ap,
                    format!("response {r}: {}", "detail ".repeat(20)),
                ),
            );
            apply_ev(
                &mut proj,
                Event::MessageFinished {
                    session,
                    message: a,
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: Some(TokenUsage {
                        input: 50,
                        output: 25,
                        ..Default::default()
                    }),
                    cause: None,
                },
            );

            let ch = if r == 0 { None } else { Some(&[][..]) };
            cache.update_profile(&agent, &proj, &model, &att, ch, Some(ActionView::Json));
            let msgs = cache.take_messages();
            let req = request_with_messages("system prompt", tools.clone(), &model, msgs, None);
            let unchanged = req.messages.len();
            let mut est = cache.request_tokens(&req, Some(unchanged), None);
            let toks = est.estimate(&req, w);
            total_scored += est.scored_messages;
            let sha = cache.request_sha256(&req, Some(1), unchanged).unwrap();

            // Spot-check exact equivalence periodically and on the final round
            if r == 0 || r % 20 == 19 || r + 1 == ROUNDS {
                let expected_msgs = projection_to_messages(&agent, &proj, &model, &att);
                assert_eq!(req.messages, expected_msgs);
                let expected_toks = TokenAccounting::default()
                    .with_tool_images(w.sends_tool_images)
                    .estimate_request(
                        &req.messages,
                        req.system.as_deref(),
                        &req.tools,
                        w.reasoning_replay,
                    );
                assert_eq!(toks, expected_toks);
                assert_eq!(sha, request_sha256(&req).unwrap());
            }

            cache.reclaim_messages(req.messages);
            cache.reclaim_tokens(est);
        }
        let inc_elapsed = inc_start.elapsed();

        // Each round adds 2 messages (user + assistant).
        // Quadratic full recompute would process 2 * (1 + 2 + ... + 120) = 14,520 messages!
        // Incremental caching processes O(1) messages per round (~240 rendered, ~240 canonicalized, ~360 scored).
        assert!(
            cache.rendered_rows <= ROUNDS * 3,
            "expected linear rendered rows, got {}",
            cache.rendered_rows
        );
        assert!(
            cache.hash_cache.canonicalized_messages <= ROUNDS * 3,
            "expected linear canonicalized hash messages, got {}",
            cache.hash_cache.canonicalized_messages
        );
        assert!(
            total_scored <= ROUNDS * 4,
            "expected linear token-scored messages, got {total_scored}"
        );
        // Sanity check that incremental 120-round run finishes well under a few seconds even in debug mode
        assert!(
            inc_elapsed.as_secs() < 10,
            "incremental 120-round run unexpectedly slow: {inc_elapsed:?}"
        );
    }

    #[test]
    fn fit_tool_feedback_tail_mutation_clamps_unchanged_and_restores_cache() {
        let session = SessionId::new();
        let mut proj = Projection::default();
        let (u1, up1) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
        apply_ev(&mut proj, crate::events::text_start(session, u1, up1));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u1, up1, "run command".into()),
        );
        let (a1, at1) = (MessageId::new(), PartId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, a1, Role::Assistant),
        );
        apply_ev(
            &mut proj,
            Event::ToolCallRequested {
                session,
                message: a1,
                part: at1,
                call: ToolCallId::new(),
                name: ToolName::new("bash"),
                input: json!({}),
                provider_data: None,
            },
        );
        let notice_id = MessageId::new();
        let notice_text = format!("{TOOL_RECOVERY_NOTICE_PREFIX} Check the interface.");
        for ev in super::super::round::system_message_events(session, notice_id, notice_text) {
            apply_ev(&mut proj, ev);
        }

        let agent = AgentName::new("build");
        let model = ModelRef::new("p/m");
        let att = AttachmentData::new();
        let mut cache = RenderedTranscriptCache::default();
        cache.update(&agent, &proj, &model, &att, None);
        assert_eq!(cache.messages().len(), 3);

        let w = ModelWindow {
            max_context: 100_000,
            usage_reporting: false,
            reasoning_replay: ReasoningReplayPolicy::SignedCurrentTurn,
            sends_tool_images: false,
        };
        let mut req = request_with_messages("sys", vec![], &model, cache.take_messages(), None);
        let feedback_tail = fit_tool_feedback(&mut req, &proj, w);
        assert!(feedback_tail.is_some());
        let (tail_idx, orig_tail) = feedback_tail.unwrap();
        assert_eq!(tail_idx, 2);

        let unchanged = req.messages.len().min(tail_idx);
        let mut est = cache.request_tokens(&req, Some(unchanged), None);
        let expected_toks = TokenAccounting::default()
            .with_tool_images(w.sends_tool_images)
            .estimate_request(
                &req.messages,
                req.system.as_deref(),
                &req.tools,
                w.reasoning_replay,
            );
        assert_eq!(est.estimate(&req, w), expected_toks);
        assert_eq!(
            cache.request_sha256(&req, Some(1), unchanged).unwrap(),
            request_sha256(&req).unwrap()
        );

        // Restore original tail before reclaiming, just as TurnHarness::reclaim_request does
        let mut restored = req.messages;
        restored.truncate(tail_idx);
        restored.push(orig_tail);
        cache.reclaim_messages(restored);
        cache.reclaim_tokens(est);

        // Next update with no changes should match projection_to_messages identically
        let expected = projection_to_messages(&agent, &proj, &model, &att);
        assert_eq!(
            cache.update(&agent, &proj, &model, &att, Some(&[])),
            expected.as_slice()
        );
        assert_eq!(cache.unchanged_prefix(), 3);
    }

    #[test]
    fn tool_payload_negative_zero_invalidates_digest_and_tokens() {
        let session = SessionId::new();
        let mut proj = Projection::default();
        let agent = AgentName::new("build");
        let model = ModelRef::new("p/m");
        let att = AttachmentData::new();
        let w = ModelWindow {
            max_context: 128_000,
            usage_reporting: false,
            reasoning_replay: ReasoningReplayPolicy::None,
            sends_tool_images: false,
        };
        let (a1, p1, call) = (MessageId::new(), PartId::new(), ToolCallId::new());
        apply_ev(
            &mut proj,
            crate::events::started(session, a1, Role::Assistant),
        );
        apply_ev(
            &mut proj,
            Event::ToolCallRequested {
                session,
                message: a1,
                part: p1,
                call,
                name: ToolName::new("read"),
                input: json!({}),
                provider_data: None,
            },
        );
        apply_ev(
            &mut proj,
            Event::ToolPartUpdated {
                session,
                message: a1,
                part: p1,
                state: TS::Completed {
                    input: json!({}),
                    output: json!(0.0),
                    time_ms: 1,
                },
            },
        );

        let mut cache = RenderedTranscriptCache::default();
        cache.update(&agent, &proj, &model, &att, None);
        let req = request_with_messages("sys", vec![], &model, cache.take_messages(), None);
        let mut est = cache.request_tokens(&req, Some(req.messages.len()), None);
        let full_toks_1 = TokenAccounting::default()
            .with_tool_images(false)
            .estimate_request(
                &req.messages,
                req.system.as_deref(),
                &req.tools,
                w.reasoning_replay,
            );
        assert_eq!(est.estimate(&req, w), full_toks_1);
        assert_eq!(
            cache
                .request_sha256(&req, Some(1), req.messages.len())
                .unwrap(),
            request_sha256(&req).unwrap()
        );
        cache.reclaim_messages(req.messages);
        cache.reclaim_tokens(est);

        // Mutate 0.0 -> -0.0: PartialEq considers them equal, but serialized bytes and tokens differ.
        let neg_zero_ev = Event::ToolPartUpdated {
            session,
            message: a1,
            part: p1,
            state: TS::Completed {
                input: json!({}),
                output: json!(-0.0),
                time_ms: 1,
            },
        };
        let ch: Vec<TranscriptChange> = TranscriptChange::from_event(&neg_zero_ev)
            .into_iter()
            .collect();
        apply_ev(&mut proj, neg_zero_ev);

        cache.update(&agent, &proj, &model, &att, Some(&ch));
        assert_eq!(cache.unchanged_prefix(), 0);
        let req2 = request_with_messages("sys", vec![], &model, cache.take_messages(), None);
        let unchanged2 = req2.messages.len();
        let mut est2 = cache.request_tokens(&req2, Some(unchanged2), None);
        let full_toks_2 = TokenAccounting::default()
            .with_tool_images(false)
            .estimate_request(
                &req2.messages,
                req2.system.as_deref(),
                &req2.tools,
                w.reasoning_replay,
            );
        assert_ne!(full_toks_1, full_toks_2);
        assert_eq!(est2.estimate(&req2, w), full_toks_2);
        assert_eq!(
            cache.request_sha256(&req2, Some(1), unchanged2).unwrap(),
            request_sha256(&req2).unwrap()
        );
        cache.reclaim_messages(req2.messages);
        cache.reclaim_tokens(est2);
    }

    #[test]
    fn cold_signed_current_turn_estimation_scans_turn_start_once() {
        const BATCHES: usize = 120;
        let session = SessionId::new();
        let mut proj = Projection::default();
        let agent = AgentName::new("build");
        let model = ModelRef::new("p/m");
        let att = AttachmentData::new();

        let (u1, up1) = (MessageId::new(), PartId::new());
        apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
        apply_ev(&mut proj, crate::events::text_start(session, u1, up1));
        apply_ev(
            &mut proj,
            crate::events::text_delta(session, u1, up1, "analyze codebase".into()),
        );

        let a1 = MessageId::new();
        apply_ev(
            &mut proj,
            crate::events::started(session, a1, Role::Assistant),
        );
        for step in 1..=BATCHES {
            apply_ev(
                &mut proj,
                Event::StepStarted {
                    session,
                    message: a1,
                    step: step as u32,
                    view: None,
                },
            );
            if step % 10 == 0 {
                let rp = PartId::new();
                apply_ev(
                    &mut proj,
                    Event::ReasoningStart {
                        session,
                        message: a1,
                        part: rp,
                        reason: None,
                    },
                );
                apply_ev(
                    &mut proj,
                    Event::ReasoningEnd {
                        session,
                        message: a1,
                        part: rp,
                        provider_data: Some(json!({
                            "type": "thinking",
                            "signature": format!("sig-{step}"),
                            "thinking": format!("step {step} reasoning")
                        })),
                    },
                );
            }
            let (tp, call) = (PartId::new(), ToolCallId::new());
            apply_ev(
                &mut proj,
                Event::ToolCallRequested {
                    session,
                    message: a1,
                    part: tp,
                    call,
                    name: ToolName::new("read"),
                    input: json!({"step": step}),
                    provider_data: None,
                },
            );
            apply_ev(
                &mut proj,
                Event::ToolResult {
                    session,
                    message: a1,
                    part: tp,
                    call,
                    output: json!({"output": "ok"}),
                    time_ms: 1,
                    authorization: None,
                },
            );
        }

        let msgs = projection_to_messages(&agent, &proj, &model, &att);
        assert_eq!(msgs.len(), BATCHES + 1);
        let req = request_with_messages("sys", vec![], &model, msgs, None);
        let w = ModelWindow {
            max_context: 200_000,
            usage_reporting: false,
            reasoning_replay: ReasoningReplayPolicy::SignedCurrentTurn,
            sends_tool_images: false,
        };

        let mut est = RequestTokenEstimate::default();
        let actual = est.estimate(&req, w);
        let expected = TokenAccounting::default()
            .with_tool_images(false)
            .estimate_request(
                &req.messages,
                req.system.as_deref(),
                &req.tools,
                w.reasoning_replay,
            );
        assert_eq!(actual, expected);
        assert_eq!(est.scored_messages, BATCHES + 1);
        assert_eq!(est.prefixes.len(), 1);
        assert_eq!(est.prefixes[0].turn_start_calls, 1);
    }

    #[test]
    fn single_assistant_tool_loop_scales_linearly_across_120_steps() {
        const STEPS: usize = 120;
        let session = SessionId::new();
        let agent = AgentName::new("build");
        let model = ModelRef::new("p/m");
        let att = AttachmentData::new();
        let w = ModelWindow {
            max_context: 200_000,
            usage_reporting: true,
            reasoning_replay: ReasoningReplayPolicy::ProviderData,
            sends_tool_images: true,
        };

        for with_encrypted_reasoning in [false, true] {
            let mut proj = Projection::default();
            let (u1, up1) = (MessageId::new(), PartId::new());
            apply_ev(&mut proj, crate::events::started(session, u1, Role::User));
            apply_ev(&mut proj, crate::events::text_start(session, u1, up1));
            apply_ev(
                &mut proj,
                crate::events::text_delta(session, u1, up1, "run 120 tool steps".into()),
            );
            let a1 = MessageId::new();
            apply_ev(
                &mut proj,
                crate::events::started(session, a1, Role::Assistant),
            );

            let mut cache = RenderedTranscriptCache::default();
            let mut total_scored = 0usize;

            for step in 1..=STEPS {
                let mut changes = Vec::new();
                let ev_step = Event::StepStarted {
                    session,
                    message: a1,
                    step: step as u32,
                    view: None,
                };
                if let Some(c) = TranscriptChange::from_event(&ev_step) {
                    changes.push(c);
                }
                apply_ev(&mut proj, ev_step);

                if with_encrypted_reasoning && (step == 1 || step % 25 == 0) {
                    let rp = PartId::new();
                    let ev_rs = Event::ReasoningStart {
                        session,
                        message: a1,
                        part: rp,
                        reason: None,
                    };
                    if let Some(c) = TranscriptChange::from_event(&ev_rs) {
                        changes.push(c);
                    }
                    apply_ev(&mut proj, ev_rs);
                    let ev_re = Event::ReasoningEnd {
                        session,
                        message: a1,
                        part: rp,
                        provider_data: Some(json!({
                            "type": "reasoning",
                            "encrypted_content": format!("enc-blob-step-{step}-{}", "x".repeat(64)),
                            "summary": [{"text": format!("summary {step}")}]
                        })),
                    };
                    if let Some(c) = TranscriptChange::from_event(&ev_re) {
                        changes.push(c);
                    }
                    apply_ev(&mut proj, ev_re);
                }

                let (tp, call) = (PartId::new(), ToolCallId::new());
                let ev_req = Event::ToolCallRequested {
                    session,
                    message: a1,
                    part: tp,
                    call,
                    name: ToolName::new("read"),
                    input: json!({"step": step}),
                    provider_data: None,
                };
                if let Some(c) = TranscriptChange::from_event(&ev_req) {
                    changes.push(c);
                }
                apply_ev(&mut proj, ev_req);

                let ev_res = Event::ToolResult {
                    session,
                    message: a1,
                    part: tp,
                    call,
                    output: json!({"output": "ok"}),
                    time_ms: 1,
                    authorization: None,
                };
                if let Some(c) = TranscriptChange::from_event(&ev_res) {
                    changes.push(c);
                }
                apply_ev(&mut proj, ev_res);

                if with_encrypted_reasoning {
                    apply_ev(
                        &mut proj,
                        Event::UsageRecorded {
                            session,
                            message: Some(a1),
                            step: Some(step as u32),
                            model: model.clone(),
                            purpose: hya_domain::domain::UsagePurpose::Turn,
                            tokens: TokenUsage {
                                input: 100 + step as u64,
                                output: 20,
                                reasoning: 400 + (step as u64) * 5,
                                ..Default::default()
                            },
                            cost: None,
                        },
                    );
                }

                let ch = if step == 1 {
                    None
                } else {
                    Some(changes.as_slice())
                };
                cache.update(&agent, &proj, &model, &att, ch);
                let msgs = cache.take_messages();
                assert_eq!(msgs.len(), step + 1);
                let req = request_with_messages("sys", vec![], &model, msgs, None);
                let unchanged = req.messages.len();
                let mut est = cache.request_tokens(&req, Some(unchanged), None);
                let toks = est.estimate(&req, w);
                let scored_now = est.scored_messages;
                total_scored += scored_now;
                let sha = cache.request_sha256(&req, Some(1), unchanged).unwrap();

                if step >= 3 {
                    assert!(
                        scored_now <= 2,
                        "expected O(1) scored messages at step {step} (enc={with_encrypted_reasoning}), got {scored_now}"
                    );
                }
                if step == 1 || step % 20 == 0 || step == STEPS {
                    let expected_msgs = projection_to_messages(&agent, &proj, &model, &att);
                    assert_eq!(req.messages, expected_msgs);
                    let expected_toks = TokenAccounting::default()
                        .with_tool_images(w.sends_tool_images)
                        .estimate_request(
                            &req.messages,
                            req.system.as_deref(),
                            &req.tools,
                            w.reasoning_replay,
                        );
                    assert_eq!(
                        toks, expected_toks,
                        "token mismatch at step {step} (enc={with_encrypted_reasoning})"
                    );
                    assert_eq!(sha, request_sha256(&req).unwrap());
                }

                cache.reclaim_messages(req.messages);
                cache.reclaim_tokens(est);
            }

            // Quadratic full rebuild/rescore across 120 steps would touch ~7,260 messages.
            // Incremental batch reuse and O(1) ProviderData prefix caching touch <= ~245.
            assert!(
                cache.rendered_messages <= STEPS * 3,
                "expected linear rendered messages (enc={with_encrypted_reasoning}), got {}",
                cache.rendered_messages
            );
            assert!(
                total_scored <= STEPS * 3,
                "expected linear token-scored messages (enc={with_encrypted_reasoning}), got {total_scored}"
            );
            assert!(
                cache.hash_cache.canonicalized_messages <= STEPS * 3,
                "expected linear canonicalized hash messages (enc={with_encrypted_reasoning}), got {}",
                cache.hash_cache.canonicalized_messages
            );
        }
    }
}
