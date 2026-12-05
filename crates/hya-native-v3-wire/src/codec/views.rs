use super::*;
use p::bundle::{AgentRole, HandoffPolicy, ModelPolicy, PreparedAgent, ResourceView};
use p::{MessageError, MessageProjection, PartProjection, Projection, SessionProjection};
use w::host as h;

/// Decode a complete agent descriptor. Omit the field mask on GetAgent.
pub fn decode_agent(a: h::AgentDescriptor) -> Result<PreparedAgent> {
    let (pol, res) = (
        required(a.model_policy, "agent model policy")?,
        required(a.resources, "agent resources")?,
    );
    Ok(PreparedAgent {
        id: a.name.into(),
        description: a.description,
        role: match h::AgentRole::try_from(a.role).unwrap_or_default() {
            h::AgentRole::Main => AgentRole::Main,
            h::AgentRole::Child => AgentRole::Child,
            _ => return Err(invalid("missing agent role")),
        },
        handoff: match h::HandoffPolicy::try_from(a.handoff).unwrap_or_default() {
            h::HandoffPolicy::Model => HandoffPolicy::Model,
            h::HandoffPolicy::Deterministic => HandoffPolicy::Deterministic,
            _ => return Err(invalid("missing handoff policy")),
        },
        color: a.color,
        prompt: a.system,
        prompt_source: a.prompt_source.map(utf8).transpose()?,
        prompt_digest: a.prompt_digest,
        model_policy: ModelPolicy {
            model: pol.model,
            category: pol.category,
            reasoning: pol.reasoning,
        },
        workdir: a.workdir.map(utf8).transpose()?,
        resource_view: ResourceView {
            allow: res.allow,
            deny: res.deny,
            aliases: res.aliases.into_iter().collect(),
            namespace: res.namespace,
        },
        can_spawn: a.can_spawn.into_iter().map(Into::into).collect(),
        private: a.private,
        advertise: a.advertise,
        hook_refs: a.hook_refs,
    })
}

/// Decode a bounded projection view.
pub fn decode_projection<M>(
    pkt: &Request<M>,
    view: h::ProjectionView,
    enc: w::Encoding,
) -> Result<Projection> {
    let mut s = SessionProjection {
        kind: if view.session_kind == 0 {
            p::SessionKind::default()
        } else {
            decode_session_kind(view.session_kind)?
        },
        permission_mode: view.permission_mode,
        initial_context: view.initial_context,
        ephemeral: view.ephemeral,
        forked_from: WireField::from_wire(pkt, view.forked_from)?,
        forked_before: WireField::from_wire(pkt, view.forked_before)?,
        file_revision: view.file_revision,
        agent_model_overrides: view
            .agent_model_overrides
            .into_iter()
            .map(|(k, v)| (k, model_ref(&v)))
            .collect(),
        ..Default::default()
    };
    if let Some(m) = view.session {
        s.id = Some(parse(&m.session)?);
        s.parent = WireField::from_wire(pkt, m.parent)?;
        s.agent = m.agent.map(Into::into);
        s.model = m.model.as_ref().map(model_ref);
        s.workdir = m.workdir.map(utf8).transpose()?;
        s.project = WireField::from_wire(pkt, m.project)?;
        s.title = m.title;
        s.metadata = decode_body(pkt, &m.metadata)?;
        s.archived = m.archived.then(|| 0.into());
    }
    let files: Vec<p::event::FileStamp> = WireField::from_wire(pkt, view.files)?;
    for f in files {
        s.files.insert(f.path.clone(), f);
    }
    if let Some(t) = view.todos {
        s.todo_last_id = t.last_id;
        s.todos = Some(WireField::from_wire(pkt, t.items)?);
    }
    for row in view.usage {
        let (m, purp, u) = (
            model_ref(&required(row.model, "serving model")?),
            decode_purpose(row.purpose)?,
            required(row.usage, "usage totals")?,
        );
        let t = p::UsageTotals {
            input: u.input,
            output: u.output,
            cache_read: u.cache_read,
            cache_write: u.cache_write,
            reasoning: u.reasoning,
            reasoning_unknown_output: u.reasoning_unknown_output,
            rounds: u.calls,
        };
        s.usage.by_model.entry(m).or_default().merge(&t);
        s.usage.by_purpose.entry(purp).or_default().merge(&t);
    }
    s.messages = view
        .messages
        .into_iter()
        .map(|r| projected_message(pkt, r, enc))
        .collect::<Result<_>>()?;
    let extensions = view
        .extensions
        .into_iter()
        .map(|r| Ok((r.bundle, body(pkt, &r.value)?)))
        .collect::<Result<_>>()?;
    Ok(Projection {
        session: s,
        extensions,
        last_seq: view.through_seq,
    })
}

fn projected_message<M>(
    pkt: &Request<M>,
    row: h::ProjectedMessage,
    enc: w::Encoding,
) -> Result<MessageProjection> {
    let msg = match (row.message, row.message_body) {
        (Some(m), None) => m,
        (None, Some(r)) => {
            let (media, bytes) = attachment(pkt, &r)?;
            let expected = if enc == w::Encoding::Protojson {
                MEDIA_JSON
            } else {
                hya_native_v3_wire::ffi::MEDIA_OPAQUE
            };
            if media != expected {
                return Err(invalid(
                    "projected message media does not match call encoding",
                ));
            }
            hya_native_v3_wire::rpc::decode_message(bytes, enc as u32)?
        }
        _ => return Err(invalid("expected one projected message body")),
    };
    let mut parts = Vec::with_capacity(msg.parts.len());
    for part in msg.parts {
        use w::message_part::Content;
        let id = parse(&part.part_id)?;
        parts.push(match required(part.content, "projected part")? {
            Content::Text(text) => PartProjection::Text { id, text },
            Content::TextBody(r) => PartProjection::Text {
                id,
                text: decode_text(pkt, "", &Some(r))?,
            },
            Content::Reasoning(r) => PartProjection::Reasoning {
                id,
                reason: r.reason,
                text: decode_text(pkt, &r.text, &r.text_body)?,
                provider_data: decode_body(pkt, &r.provider_data)?,
            },
            Content::Tool(t) => {
                let mut state = required(t.state, "projected tool phase")?;
                if state.phase == w::ToolPartPhase::Error as i32 && state.error_message.is_none() {
                    state.error_message = Some(String::new());
                }
                PartProjection::Tool {
                    id,
                    call: parse(&t.call_id)?,
                    name: t.name.into(),
                    state: decode_tool_state(pkt, &state)?,
                    eviction_notice: t.eviction_notice,
                    provider_data: decode_body(pkt, &t.provider_data)?,
                }
            }
            Content::Media(_) => continue,
        });
    }
    Ok(MessageProjection {
        id: parse(&msg.message_id)?,
        role: decode_role(msg.role)?,
        agent: msg.agent.map(Into::into),
        model: msg.model.as_ref().map(model_ref),
        time_created: row.created_millis,
        time_updated: row.updated_millis,
        config_generation: row.config_generation.map(p::ConfigGeneration::from_raw),
        finish: (msg.finish != 0)
            .then(|| decode_finish(msg.finish))
            .transpose()?,
        cause: (row.finish_cause != 0)
            .then(|| decode_cause(row.finish_cause))
            .transpose()?,
        tokens: msg.tokens.map(decode_usage),
        usage: None,
        files: WireField::from_wire(pkt, row.files)?,
        agents: WireField::from_wire(pkt, row.agents)?,
        parts,
        last_step_start: msg.last_step_start.map(|v| v as usize),
        folded_parts: row.folded_parts as usize,
        file_changes: row
            .file_changes
            .into_iter()
            .map(|r| {
                let f = required(r.file, "file change")?;
                Ok(p::FileChangeRecord {
                    call: WireField::from_wire(pkt, r.call_id)?,
                    path: utf8(f.path)?,
                    before: WireField::from_wire(pkt, f.before)?,
                    observed: f.observed,
                })
            })
            .collect::<Result<_>>()?,
        error: row.error.map(|e| MessageError {
            code: e.detail.map_or_else(|| e.code.to_string(), |d| d.reason),
            message: e.message,
        }),
    })
}
