//! Stream the authorized render directly. Only an individual structured
//! field needs a temporary encoding, never the complete model request.
use super::{
    Error, Streaming, failure,
    wire::context::{
        build_request as req, build_request_tag as tag, build_response as resp,
        build_response_tag as reply,
    },
};
use futures::future::BoxFuture;
use hya_bus_host::load::engine_stream::items::Items;
use hya_domain::domain::{Role, ToolPartState};
use hya_engine::modules::{
    ContextBuilder, ContextInput, ContextItem, ContextKind, ContextMessage, ContextOrigin,
    ContextPart, ContextPlan, ContextTransfer, ModuleBinding, ModuleError, ResultLimit,
};
use prost::Message;
use serde_json::Value;

fn count(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| Error::Limit)
}

fn json(value: &Value) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(value).map_err(|_| Error::BadReply)
}

async fn send(io: &mut Items<'_>, tag: u8, message: impl Message) -> Result<(), Error> {
    io.encode(tag, message.encoded_len(), |buf| message.encode_raw(buf))
        .await
}

async fn prompt(io: &mut Items<'_>, input: &ContextInput<'_>) -> Result<(), Error> {
    io.bytes(tag::SYSTEM, input.system.as_bytes()).await?;
    for tool in input.tools {
        send(
            io,
            tag::TOOL,
            req::Tool {
                name: tool.name.as_str().into(),
                description: tool.description.clone(),
                input_schema_json: json(&tool.input_schema)?,
                output_schema_json: tool.output_schema.as_ref().map(json).transpose()?,
            },
        )
        .await?;
    }
    Ok(())
}

async fn layout(io: &mut Items<'_>, input: &ContextInput<'_>) -> Result<(), Error> {
    for unit in input.units {
        let kind = match unit.kind {
            ContextKind::Summary => req::Kind::Summary,
            ContextKind::HistoryTurn => req::Kind::HistoryTurn,
            ContextKind::ActiveTurn => req::Kind::ActiveTurn,
            ContextKind::Notice => req::Kind::Notice,
        };
        send(
            io,
            tag::UNIT,
            req::Unit {
                unit_ref: unit.unit_ref,
                kind: kind.into(),
                required: unit.required,
                estimated_tokens: unit.estimated_tokens as u64,
                message_count: count(unit.messages.len())?,
            },
        )
        .await?;
        for message in unit.messages {
            let origin = match message.origin {
                ContextOrigin::Summary => req::Origin::Summary,
                ContextOrigin::User => req::Origin::User,
                ContextOrigin::Steering => req::Origin::Steering,
                ContextOrigin::Assistant => req::Origin::Assistant,
                ContextOrigin::Notice => req::Origin::Notice,
            };
            let role = match message.role {
                Role::User => req::Role::User,
                Role::Assistant => req::Role::Assistant,
                Role::System => req::Role::System,
            };
            let result_refs = message
                .parts()
                .filter_map(|p| match p {
                    ContextPart::Tool { result_ref, .. } => result_ref,
                    _ => None,
                })
                .collect();
            send(
                io,
                tag::LAYOUT,
                req::Layout {
                    origin: origin.into(),
                    role: role.into(),
                    batch: count(message.batch)?,
                    result_refs,
                },
            )
            .await?;
        }
    }
    Ok(())
}

async fn body(io: &mut Items<'_>, message: &ContextMessage<'_>) -> Result<(), Error> {
    io.bytes(tag::MESSAGE, &[]).await?;
    for part in message.parts() {
        match part {
            ContextPart::Text(text) => io.bytes(tag::TEXT, text.as_bytes()).await?,
            ContextPart::Reasoning(text) => io.bytes(tag::REASONING, text.as_bytes()).await?,
            ContextPart::Media {
                media_type,
                data,
                filename,
            } => {
                send(
                    io,
                    tag::MEDIA,
                    req::Media {
                        media_type: media_type.into(),
                        filename: filename.map(str::to_owned),
                    },
                )
                .await?;
                io.bytes(tag::DATA, data.as_bytes()).await?;
            }
            ContextPart::Tool { name, state, .. } => {
                let (phase, input, error, time_ms) = match state {
                    ToolPartState::Pending { input } => (req::State::Pending, input, None, None),
                    ToolPartState::Running { input } => (req::State::Running, input, None, None),
                    ToolPartState::Completed { input, time_ms, .. } => {
                        (req::State::Completed, input, None, Some(*time_ms))
                    }
                    ToolPartState::Error { input, value, .. } => {
                        (req::State::Error, input, value.as_ref(), None)
                    }
                };
                send(
                    io,
                    tag::CALL,
                    req::Call {
                        name: name.into(),
                        state: phase.into(),
                        input_json: json(input)?,
                        error_value_json: error.map(json).transpose()?,
                        time_ms,
                    },
                )
                .await?;
                match state {
                    ToolPartState::Completed {
                        output: Value::String(text),
                        ..
                    } => io.bytes(tag::OUTPUT_TEXT, text.as_bytes()).await?,
                    ToolPartState::Completed { output, .. } => {
                        io.bytes(tag::OUTPUT_JSON, &json(output)?).await?
                    }
                    ToolPartState::Error { message, .. } => {
                        io.bytes(tag::ERROR, message.as_bytes()).await?
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

async fn plan(
    mut io: Items<'_>,
    input: &ContextInput<'_>,
    transfer: &ContextTransfer,
    can_retain: bool,
) -> Result<ContextPlan, Error> {
    let mut repairable = transfer.base.is_some();
    let mut items = Vec::new();
    let mut used = 0;
    loop {
        let (kind, data) = io.read().await?;
        let item = match kind {
            reply::NEED_BASE if repairable && items.is_empty() => {
                let request = resp::NeedBase::decode(data).map_err(|_| Error::BadReply)?;
                if request.target != transfer.target {
                    return Err(Error::BadReply);
                }
                io.resume_upload()?;
                repairable = false;
                // The peer cannot select a range or ask for a different snapshot.
                if !transfer.replace_prompt {
                    prompt(&mut io, input).await?;
                }
                for message in input
                    .units
                    .iter()
                    .flat_map(|u| u.messages)
                    .take(transfer.keep)
                {
                    body(&mut io, message).await?;
                }
                io.bytes(tag::REPAIR_END, &[]).await?;
                io.flush().await?;
                continue;
            }
            reply::USE => {
                used += 1;
                if used > input.units.len() {
                    return Err(Error::BadReply);
                }
                let keep = resp::Use::decode(data).map_err(|_| Error::BadReply)?;
                ContextItem::Use {
                    unit_ref: keep.unit_ref,
                    limits: keep
                        .limits
                        .into_iter()
                        .map(|l| ResultLimit {
                            result_ref: l.result_ref,
                            max_tokens: l.max_tokens as usize,
                        })
                        .collect(),
                }
            }
            reply::INJECT => {
                let note = resp::Inject::decode(data).map_err(|_| Error::BadReply)?;
                if note.text.trim().is_empty() || note.sources.len() > input.units.len() {
                    return Err(Error::BadReply);
                }
                ContextItem::Inject {
                    text: note.text,
                    sources: note.sources,
                }
            }
            reply::FAILED if items.is_empty() && data.is_empty() => {
                io.finish().await?;
                return Err(Error::Provider(super::STATUS_INTERNAL));
            }
            reply::RESULT => {
                let result = resp::Result::decode(data).map_err(|_| Error::BadReply)?;
                if result.target != transfer.target || (result.retained && !can_retain) {
                    return Err(Error::BadReply);
                }
                let plan = match result.plan() {
                    resp::Plan::Preserve if items.is_empty() => ContextPlan::Preserve,
                    resp::Plan::Compose => ContextPlan::Compose { items },
                    _ => return Err(Error::BadReply),
                };
                io.finish().await?;
                if result.retained {
                    transfer.confirm_retained();
                }
                return Ok(plan);
            }
            _ => return Err(Error::BadReply),
        };
        items.push(item);
    }
}

impl Streaming {
    async fn build_context(&self, input: &ContextInput<'_>) -> Result<ContextPlan, Error> {
        let binding = &self.binding;
        let transfer = input.transfer.as_ref().ok_or(Error::BadReply)?;
        let deadline = input.deadline.ok_or(Error::Deadline)?;
        let records = self
            .operation
            .open(
                self.root,
                &binding.revoked,
                deadline,
                binding.max_output_bytes,
            )
            .await?;
        let mut io = Items::new(records);
        send(
            &mut io,
            tag::BEGIN,
            req::Begin {
                sync: Some(req::Sync {
                    target: transfer.target.to_vec(),
                    base: transfer.base.map(|b| b.to_vec()),
                    keep: count(transfer.keep)?,
                    replace_prompt: transfer.replace_prompt,
                    cache_bytes: self.cache_bytes as u64,
                }),
                model: input.model.as_str().into(),
                max_context: input.budget.max_context,
                overhead_tokens: input.budget.overhead_tokens as u64,
                reserved_output_tokens: input.budget.reserved_output_tokens,
                tool_count: count(input.tools.len())?,
                unit_count: count(input.units.len())?,
                message_count: count(input.units.iter().map(|u| u.messages.len()).sum())?,
            },
        )
        .await?;
        if transfer.replace_prompt {
            prompt(&mut io, input).await?;
        }
        layout(&mut io, input).await?;
        for message in input
            .units
            .iter()
            .flat_map(|u| u.messages)
            .skip(transfer.keep)
        {
            body(&mut io, message).await?;
        }
        io.bytes(tag::INPUT_END, &[]).await?;
        io.flush().await?;
        plan(io, input, transfer, self.cache_bytes > 0).await
    }
}

impl ContextBuilder for Streaming {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.binding)
    }

    fn build<'a>(
        &'a self,
        input: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        Box::pin(async move { self.build_context(input).await.map_err(failure) })
    }
}
