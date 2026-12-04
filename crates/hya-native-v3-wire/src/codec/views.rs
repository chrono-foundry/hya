use super::*;
use hya_native_v3_wire::domain::bundle::{
    AgentRole, HandoffPolicy, ModelPolicy, PreparedAgent, ResourceView,
};
use hya_native_v3_wire::domain::{
    MessageError, MessageProjection, PartProjection, Projection, SessionProjection,
};
use w::host as h;

/// Decode a complete agent descriptor. Omit the field mask on GetAgent.
pub fn decode_agent(agent: h::AgentDescriptor) -> Result<PreparedAgent> {
    let policy = required(agent.model_policy, "agent model policy")?;
    let resources = required(agent.resources, "agent resources")?;
    Ok(PreparedAgent {
        id: agent.name.into(),
        description: agent.description,
        role: match h::AgentRole::try_from(agent.role).unwrap_or_default() {
            h::AgentRole::Main => AgentRole::Main,
            h::AgentRole::Child => AgentRole::Child,
            _ => return Err(invalid("missing agent role")),
        },
        handoff: match h::HandoffPolicy::try_from(agent.handoff).unwrap_or_default() {
            h::HandoffPolicy::Model => HandoffPolicy::Model,
            h::HandoffPolicy::Deterministic => HandoffPolicy::Deterministic,
            _ => return Err(invalid("missing handoff policy")),
        },
        color: agent.color,
        prompt: agent.system,
        prompt_source: agent.prompt_source.map(decode_path_text).transpose()?,
        prompt_digest: agent.prompt_digest,
        model_policy: ModelPolicy {
            model: policy.model,
            category: policy.category,
            reasoning: policy.reasoning,
        },
        workdir: agent.workdir.map(decode_path_text).transpose()?,
        resource_view: ResourceView {
            allow: resources.allow,
            deny: resources.deny,
            aliases: resources.aliases.into_iter().collect(),
            namespace: resources.namespace,
        },
        can_spawn: agent.can_spawn.into_iter().map(Into::into).collect(),
        private: agent.private,
        advertise: agent.advertise,
        hook_refs: agent.hook_refs,
    })
}

/// Decode a bounded projection view. The result contains only the fields and
/// message page selected by the request. The wire archive bit maps to a zero
/// timestamp sentinel. For full event-derived state, fold the event log.
pub fn decode_projection<M>(
    packet: &Request<M>,
    view: h::ProjectionView,
    encoding: w::Encoding,
) -> Result<Projection> {
    let mut session = SessionProjection {
        kind: if view.session_kind == 0 {
            p::SessionKind::default()
        } else {
            decode_session_kind(view.session_kind)?
        },
        permission_mode: view.permission_mode,
        initial_context: view.initial_context,
        ephemeral: view.ephemeral,
        forked_from: view.forked_from.as_deref().map(parse).transpose()?,
        forked_before: view.forked_before.as_deref().map(parse).transpose()?,
        file_revision: view.file_revision,
        agent_model_overrides: view
            .agent_model_overrides
            .into_iter()
            .map(|(key, value)| (key, model_ref(&value)))
            .collect(),
        ..Default::default()
    };
    if let Some(meta) = view.session {
        session.id = Some(parse(&meta.session)?);
        session.parent = meta.parent.as_deref().map(parse).transpose()?;
        session.agent = meta.agent.map(Into::into);
        session.model = meta.model.as_ref().map(model_ref);
        session.workdir = meta.workdir.map(decode_path_text).transpose()?;
        session.project = meta.project.as_deref().map(parse).transpose()?;
        session.title = meta.title;
        session.metadata = decode_body(packet, &meta.metadata)?;
        session.archived = meta.archived.then(|| 0.into());
    }
    for file in view.files {
        let path = decode_path_text(file.path)?;
        session.files.insert(
            path.clone(),
            p::event::FileStamp {
                path,
                mtime_ns: file.mtime_ns,
                size: file.size,
            },
        );
    }
    if let Some(todos) = view.todos {
        session.todo_last_id = todos.last_id;
        session.todos = Some(
            todos
                .items
                .into_iter()
                .map(|item| {
                    Ok(p::TodoItem {
                        id: item.id,
                        content: item.content,
                        status: decode_todo_status(item.status)?,
                    })
                })
                .collect::<Result<_>>()?,
        );
    }
    for row in view.usage {
        let model = model_ref(&required(row.model, "serving model")?);
        let purpose = decode_purpose(row.purpose)?;
        let usage = required(row.usage, "usage totals")?;
        let totals = p::UsageTotals {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            reasoning: usage.reasoning,
            reasoning_unknown_output: usage.reasoning_unknown_output,
            rounds: usage.calls,
            legacy_messages: 0,
        };
        session
            .usage
            .by_model
            .entry(model)
            .or_default()
            .merge(&totals);
        session
            .usage
            .by_purpose
            .entry(purpose)
            .or_default()
            .merge(&totals);
    }
    session.messages = view
        .messages
        .into_iter()
        .map(|row| projected_message(packet, row, encoding))
        .collect::<Result<_>>()?;
    let extensions = view
        .extensions
        .into_iter()
        .map(|row| Ok((row.bundle, body(packet, &row.value)?)))
        .collect::<Result<_>>()?;
    Ok(Projection {
        session,
        extensions,
        last_seq: view.through_seq,
    })
}

fn projected_message<M>(
    packet: &Request<M>,
    row: h::ProjectedMessage,
    encoding: w::Encoding,
) -> Result<MessageProjection> {
    let message = match (row.message, row.message_body) {
        (Some(message), None) => message,
        (None, Some(reference)) => {
            let (media, bytes) = attachment(packet, &reference)?;
            let expected = if encoding == w::Encoding::Protojson {
                MEDIA_JSON
            } else {
                hya_native_v3_wire::ffi::MEDIA_OPAQUE
            };
            if media != expected {
                return Err(invalid(
                    "projected message media does not match call encoding",
                ));
            }
            hya_native_v3_wire::rpc::decode_message(bytes, encoding as u32)?
        }
        _ => return Err(invalid("expected one projected message body")),
    };
    let mut parts = Vec::with_capacity(message.parts.len());
    for part in message.parts {
        use w::message_part::Content;
        let id = parse(&part.part_id)?;
        parts.push(match required(part.content, "projected part")? {
            Content::Text(text) => PartProjection::Text { id, text },
            Content::TextBody(reference) => PartProjection::Text {
                id,
                text: decode_text(packet, "", &Some(reference))?,
            },
            Content::Reasoning(reasoning) => PartProjection::Reasoning {
                id,
                reason: reasoning.reason,
                text: decode_text(packet, &reasoning.text, &reasoning.text_body)?,
                provider_data: decode_body(packet, &reasoning.provider_data)?,
            },
            Content::Tool(tool) => {
                let mut state = required(tool.state, "projected tool phase")?;
                if state.phase == w::ToolPartPhase::Error as i32 && state.error_message.is_none() {
                    state.error_message = Some(String::new());
                }
                PartProjection::Tool {
                    id,
                    call: parse(&tool.call_id)?,
                    name: tool.name.into(),
                    state: decode_tool_state(packet, &state)?,
                    eviction_notice: tool.eviction_notice,
                    provider_data: decode_body(packet, &tool.provider_data)?,
                }
            }
            Content::Media(_) => continue,
        });
    }
    let read_jsons = |refs: Vec<w::AttachmentRef>| {
        refs.into_iter()
            .map(|reference| body(packet, &Some(reference)))
            .collect::<Result<Vec<_>>>()
    };
    Ok(MessageProjection {
        id: parse(&message.message_id)?,
        role: decode_role(message.role)?,
        agent: message.agent.map(Into::into),
        model: message.model.as_ref().map(model_ref),
        time_created: row.created_millis,
        time_updated: row.updated_millis,
        config_generation: row.config_generation.map(p::ConfigGeneration::from_raw),
        finish: (message.finish != 0)
            .then(|| decode_finish(message.finish))
            .transpose()?,
        cause: (row.finish_cause != 0)
            .then(|| decode_cause(row.finish_cause))
            .transpose()?,
        tokens: message.tokens.map(decode_usage),
        usage: None,
        files: read_jsons(row.files)?,
        agents: read_jsons(row.agents)?,
        parts,
        last_step_start: message.last_step_start.map(|v| v as usize),
        folded_parts: row.folded_parts as usize,
        file_changes: row
            .file_changes
            .into_iter()
            .map(|record| {
                let file = required(record.file, "file change")?;
                Ok(p::FileChangeRecord {
                    call: record.call_id.as_deref().map(parse).transpose()?,
                    path: decode_path_text(file.path)?,
                    before: decode_file_state(file.before)?,
                    observed: file.observed,
                })
            })
            .collect::<Result<_>>()?,
        error: row.error.map(|error| MessageError {
            code: error
                .detail
                .map_or_else(|| error.code.to_string(), |detail| detail.reason),
            message: error.message,
        }),
    })
}
