use super::*;
use abi::HostEventBus as _;
use hya_native_v3_wire::wire::stream;
use hya_proto as p;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

fn model_call(req: &Request<h::ModelCall>) -> Result<abi::ModelCallRequest> {
    let call = &req.message;
    Ok(abi::ModelCallRequest {
        model: call.model.as_ref().map(model_ref),
        system: call.system.clone(),
        messages: call
            .messages
            .iter()
            .map(|message| decode_message(req, message))
            .collect::<Result<_>>()?,
        tools: call
            .tools
            .iter()
            .map(|tool| {
                Ok(p::ToolSchema {
                    name: tool.name.clone().into(),
                    description: tool.description.clone(),
                    input_schema: body(req, &tool.input_schema)?,
                    output_schema: decode_body(req, &tool.output_schema)?,
                })
            })
            .collect::<Result<_>>()?,
        temperature: call.temperature,
        max_tokens: call.max_tokens,
        reasoning_effort: call
            .reasoning_effort
            .clone()
            .or_else(|| call.model.as_ref()?.reasoning.clone()),
        json_schema: decode_body(req, &call.json_schema)?,
        purpose: (call.purpose != 0)
            .then(|| decode_purpose(call.purpose))
            .transpose()?,
    })
}

fn invocation<M>(packet: &mut Request<M>, tool: abi::ModelToolCall) -> Result<w::ToolInvocation> {
    Ok(w::ToolInvocation {
        call_id: tool.id.to_string(),
        tool: tool.name.0,
        arguments: Some(json(packet, &tool.arguments)?),
    })
}

impl model_caller::Handler<Incoming, Attachment> for Services {
    async fn complete(
        &self,
        call: &Incoming,
        req: Request<h::ModelCall>,
    ) -> Response<h::CompleteResponse> {
        let request = model_call(&req)?;
        let response = turn::cancellable(call, |cancel| {
            self.host.model_caller().complete(request, cancel)
        })
        .await?;
        let mut reply = Packet::<h::CompleteResponse, _>::default();
        let (text_value, text_body) = text(&mut reply, &response.text)?;
        let (reasoning, reasoning_body) = match response.reasoning {
            Some(reasoning) => {
                let (inline, body) = text(&mut reply, &reasoning)?;
                (body.is_none().then_some(inline), body)
            }
            None => (None, None),
        };
        reply.message = h::CompleteResponse {
            model: Some(model(&response.model)),
            text: text_value,
            text_body,
            reasoning,
            reasoning_body,
            tool_calls: response
                .tool_calls
                .into_iter()
                .map(|tool| invocation(&mut reply, tool))
                .collect::<Result<_>>()?,
            finish_reason: finish(response.finish_reason),
            usage: response.usage.map(usage),
        };
        Ok(reply)
    }

    async fn stream(
        &self,
        call: &Incoming,
        req: Request<h::ModelCall>,
    ) -> Response<h::StreamResponse> {
        use abi::ModelStreamChunk::*;
        use stream::model_chunk::Update;
        call.require_counted()?;
        let request = model_call(&req)?;
        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let mut receiver = tokio::select! {
            _ = call.cancelled() => return Err(STATUS_CANCELLED.into()),
            result = self.host.model_caller().stream(request, cancel.clone()) => result.map_err(host_error)?,
        };
        loop {
            call.wait_for_frame_credit().await?;
            let item = tokio::select! {
                _ = call.cancelled() => return Err(STATUS_CANCELLED.into()),
                item = receiver.recv() => item,
            };
            let Some(item) = item else {
                break;
            };
            let item = item.map_err(host_error)?;
            let finished = matches!(item, Finished(_));
            let mut reply = Packet::<stream::ModelChunk, _>::default();
            reply.message.update = Some(match item {
                TextDelta(value) => {
                    let (inline, body) = text(&mut reply, &value)?;
                    body.map_or(Update::TextDelta(inline), Update::TextBody)
                }
                ReasoningDelta(value) => {
                    let (inline, body) = text(&mut reply, &value)?;
                    body.map_or(Update::ReasoningDelta(inline), Update::ReasoningBody)
                }
                ToolCall(tool) => Update::ToolCall(invocation(&mut reply, tool)?),
                Usage(value) => Update::Usage(usage(value)),
                Finished(value) => Update::Finished(finish(value)),
            });
            frame(call, reply).await?;
            if finished {
                break;
            }
        }
        Ok(Packet::default())
    }

    async fn compact_window(
        &self,
        _: &Incoming,
        req: Request<h::CompactWindowRequest>,
    ) -> Response<h::CompactWindowResponse> {
        let model = model_ref(required(req.message.model.as_ref(), "model")?);
        let messages = req
            .message
            .messages
            .iter()
            .map(|row| decode_message(&req, row))
            .collect::<Result<Vec<_>>>()?;
        let marker = self
            .host
            .model_caller()
            .compact_window(&model, &messages)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::CompactWindowResponse, _>::default();
        if let Some(marker) = marker {
            let (inline, body) = text(&mut reply, &marker)?;
            reply.message.marker = body.is_none().then_some(inline);
            reply.message.marker_body = body;
        }
        Ok(reply)
    }

    async fn resolve_model_route(
        &self,
        _: &Incoming,
        req: Request<h::ResolveModelRouteRequest>,
    ) -> Response<h::ResolvedModelRoute> {
        let entries = req
            .message
            .candidates
            .into_iter()
            .map(|row| {
                Ok(abi::ModelRouteEntry {
                    model: model_ref(&required(row.model, "model")?),
                    reasoning: row.reasoning,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let route = self
            .host
            .model_caller()
            .resolve_model_route(&entries)
            .await
            .map_err(host_error)?;
        Ok(Packet::new(turn::encode_route(route)))
    }

    async fn model_catalog(
        &self,
        _: &Incoming,
        req: Request<h::ModelCatalogRequest>,
    ) -> Response<h::ModelCatalogResponse> {
        let fields = ["default_model", "providers", "models", "categories"];
        let selected = mask(req.message.field_mask.as_ref(), &fields, &fields)?;
        let catalog = self
            .host
            .model_caller()
            .model_catalog()
            .await
            .map_err(host_error)?;
        let (offset, max, key) = cursor(
            req.message.page.as_ref(),
            &(&self.bundle, "models", &req.message.field_mask),
        )?;
        let total = (if selected.contains("models") {
            catalog.models.len()
        } else {
            0
        })
        .max(if selected.contains("categories") {
            catalog.categories.len()
        } else {
            0
        })
        .max(if selected.contains("providers") {
            catalog.providers.len()
        } else {
            0
        });
        Ok(Packet::new(h::ModelCatalogResponse {
            default_model: selected
                .contains("default_model")
                .then(|| model(&catalog.default_model)),
            providers: if selected.contains("providers") {
                catalog
                    .providers
                    .into_iter()
                    .skip(offset)
                    .take(max)
                    .collect()
            } else {
                Vec::new()
            },
            models: if selected.contains("models") {
                catalog
                    .models
                    .into_iter()
                    .skip(offset)
                    .take(max)
                    .map(|row| h::ModelCatalogEntry {
                        model: Some(w::ModelRef {
                            provider: row.provider_id,
                            model: row.model_id,
                            reasoning: None,
                        }),
                        servable: row.servable,
                        reasoning_variants: row.reasoning_variants,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            categories: if selected.contains("categories") {
                catalog
                    .categories
                    .into_iter()
                    .skip(offset)
                    .take(max)
                    .map(|(category, models)| h::CategoryRoute {
                        category,
                        candidates: models.iter().map(model).collect(),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            next_cursor: next_cursor(key, offset.saturating_add(max), total),
        }))
    }
}

impl event_bus::Handler<Incoming, Attachment> for Services {
    async fn subscribe(
        &self,
        call: &Incoming,
        req: Request<h::SubscribeRequest>,
    ) -> Response<h::SubscribeResponse> {
        call.require_counted()?;
        let filter = req.message.filter.unwrap_or_default();
        let sessions = filter
            .sessions
            .iter()
            .map(|session| parse(session))
            .collect::<Result<HashSet<p::SessionId>>>()?;
        let mut receiver = self.host.event_bus().subscribe().map_err(host_error)?;
        let mut last = std::collections::HashMap::new();
        if let Some(after) = req.message.after_seq {
            if sessions.len() != 1 {
                return Err(invalid("event replay requires exactly one session"));
            }
            for &session in &sessions {
                let mut cursor = after;
                loop {
                    let entries = self
                        .host
                        .session_store()
                        .read_events(session, Some(p::EventSeq(cursor)), Some(PAGE_ITEMS))
                        .await
                        .map_err(host_error)?;
                    for entry in &entries {
                        observe(call, entry, &filter).await?;
                        cursor = entry.seq.0;
                    }
                    if entries.len() < PAGE_ITEMS {
                        break;
                    }
                }
                last.insert(session, cursor);
            }
        }
        loop {
            let item = tokio::select! {
                _ = call.cancelled() => return Err(STATUS_CANCELLED.into()),
                event = receiver.recv() => event,
            };
            match item {
                Ok(item) => {
                    let id = item.event.session();
                    if !sessions.is_empty() && id.is_none_or(|id| !sessions.contains(&id)) {
                        continue;
                    }
                    if let Some(seq) = id.and_then(|id| last.get_mut(&id))
                        && item.seq.0 != 0
                    {
                        if item.seq.0 <= *seq {
                            continue;
                        }
                        *seq = item.seq.0;
                    }
                    observe(call, &item, &filter).await?;
                }
                Err(RecvError::Closed) => return Ok(Packet::default()),
                Err(RecvError::Lagged(_))
                    if req.message.delivery_class == w::DeliveryClass::Droppable as i32 => {}
                Err(RecvError::Lagged(_)) => {
                    return Err(error(
                        STATUS_DATA_LOSS,
                        "event stream lagged; resume from the last durable sequence",
                    ));
                }
            }
        }
    }

    async fn publish_extension(
        &self,
        _: &Incoming,
        req: Request<h::PublishExtensionRequest>,
    ) -> Response<w::Empty> {
        let msg = &req.message;
        self.scoped
            .publish_extension(
                parse(&msg.session)?,
                &msg.bundle,
                &msg.kind,
                body(&req, &msg.payload)?,
            )
            .await
            .map_err(host_error)?;
        Ok(Packet::default())
    }
}

async fn observe(call: &Incoming, entry: &p::Envelope, filter: &stream::EventFilter) -> Result<()> {
    if !filter.owner_bundles.is_empty()
        && !matches!(&entry.event,
        p::Event::Extension { bundle, .. } if filter.owner_bundles.contains(bundle))
    {
        return Ok(());
    }
    let mut reply = Packet::<stream::ObserverEvent, _>::default();
    let event = session::bounded_envelope(&mut reply, entry)?;
    if !filter.event_kinds.is_empty()
        && !filter.event_kinds.iter().any(|name| {
            name == event_kind(
                event
                    .event
                    .as_ref()
                    .unwrap_or_else(|| unreachable!("encoded event")),
            )
        })
    {
        return Ok(());
    }
    reply.message.envelope = Some(event);
    frame(call, reply).await
}
