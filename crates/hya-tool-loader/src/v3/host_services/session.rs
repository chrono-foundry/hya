use super::*;
use abi::HostSessionStore as _;
use hya_proto as p;
use prost::Message as _;

impl session_store::Handler<Incoming, Attachment> for Services {
    async fn session_exists(
        &self,
        _: &Incoming,
        req: Request<w::SessionRef>,
    ) -> Response<h::SessionExistsResponse> {
        let exists = self
            .host
            .session_store()
            .session_exists(parse(&req.message.session)?)
            .await
            .map_err(host_error)?;
        Ok(Packet::new(h::SessionExistsResponse { exists }))
    }

    async fn read_events(
        &self,
        call: &Incoming,
        req: Request<h::ReadEventsRequest>,
    ) -> Response<h::ReadEventsResponse> {
        let session = parse(&req.message.session)?;
        let range = req.message.range.unwrap_or_default();
        let max = limit(range.limit);
        let after = range.after.unwrap_or_default();
        let through = range.through.unwrap_or(u64::MAX);
        let mut response = Packet::<h::ReadEventsResponse, _>::default();
        if after >= through {
            return Ok(response);
        }
        let entries = self
            .host
            .session_store()
            .read_events(session, Some(p::EventSeq(after)), Some(max + 1))
            .await
            .map_err(host_error)?;
        for item in entries.iter().take_while(|entry| entry.seq.0 <= through) {
            if response.message.envelopes.len() == max {
                response.message.next_after =
                    response.message.envelopes.last().map(|entry| entry.seq);
                break;
            }
            let checkpoint = response.attachments.len();
            let wire = bounded_envelope(&mut response, item)?;
            response.message.envelopes.push(wire);
            // Reserve space for the cursor when another row exists.
            response.message.next_after = Some(item.seq.0);
            if !fits(
                call.options.encoding,
                &response.message,
                response.message.encoded_len(),
            )? {
                response.attachments.truncate(checkpoint);
                response.message.envelopes.pop();
                response.message.next_after =
                    response.message.envelopes.last().map(|entry| entry.seq);
                return Ok(response);
            }
            response.message.next_after = None;
        }
        Ok(response)
    }

    async fn append_events(
        &self,
        _: &Incoming,
        req: Request<h::AppendEventsRequest>,
    ) -> Response<h::AppendEventsResponse> {
        let session = parse(&req.message.session)?;
        let fence = self.fence(req.message.fence.as_ref()).await?;
        check_write_count(req.message.events.len())?;
        let events = req
            .message
            .events
            .iter()
            .cloned()
            .map(|event| decode_event(&req, session, event))
            .collect::<Result<_>>()?;
        let result = self
            .scoped
            .append_events(session, fence, events)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::AppendEventsResponse, _>::default();
        for entry in &result {
            let wire = bounded_envelope(&mut reply, entry)?;
            reply.message.envelopes.push(wire);
        }
        Ok(reply)
    }

    async fn append_extension_event(
        &self,
        _: &Incoming,
        req: Request<h::AppendExtensionEventRequest>,
    ) -> Response<h::AppendExtensionEventResponse> {
        let h::AppendExtensionEventRequest {
            session,
            bundle,
            kind,
            payload,
            fence,
        } = &req.message;
        let fence = self.fence(fence.as_ref()).await?;
        let entry = self
            .scoped
            .append_extension_event(parse(session)?, bundle, kind, body(&req, payload)?, fence)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::AppendExtensionEventResponse, _>::default();
        reply.message.envelope = Some(bounded_envelope(&mut reply, &entry)?);
        Ok(reply)
    }

    async fn read_projection(
        &self,
        call: &Incoming,
        req: Request<h::ReadProjectionRequest>,
    ) -> Response<h::ReadProjectionResponse> {
        let h::ReadProjectionRequest {
            session,
            field_mask,
            range,
            page,
            observe_bundles,
        } = req.message;
        let selected = mask(
            field_mask.as_ref(),
            &[
                "session",
                "last_seq",
                "through_seq",
                "revision",
                "extensions",
                "messages",
                "messages.text",
                "messages.tools",
                "messages.tool_bodies",
                "messages.reasoning",
            ],
            &["session", "last_seq"],
        )?;
        let projection = self
            .host
            .session_store()
            .read_projection(parse(&session)?)
            .await
            .map_err(host_error)?;
        let view = &projection.session;
        let mut reply = Packet::<h::ReadProjectionResponse, _>::default();
        let mut output = h::ProjectionView {
            revision: projection.last_seq,
            through_seq: projection.last_seq,
            ..Default::default()
        };
        if selected.contains("session") {
            output.session = view
                .id
                .map(|id| {
                    summary(
                        &mut reply,
                        abi::SessionSummaryMeta {
                            session: id,
                            parent: view.parent,
                            agent: view.agent.clone(),
                            model: view.model.clone(),
                            workdir: view.workdir.clone(),
                            title: view.title.clone(),
                            project: view.project,
                            archived: view.is_archived(),
                            metadata: view.metadata.clone().unwrap_or(Value::Null),
                            event_count: projection.last_seq,
                        },
                    )
                })
                .transpose()?;
            output.session_kind = session_kind(view.kind);
            output.ephemeral = view.ephemeral;
            output.permission_mode = view.permission_mode.clone();
        }
        if selected.contains("extensions") {
            let mut observed = observe_bundles
                .iter()
                .map(String::as_str)
                .collect::<HashSet<_>>();
            observed.insert(&self.bundle);
            if observed.len() > PAGE_ITEMS {
                return Err(invalid("too many observed bundle namespaces"));
            }
            for (bundle, value) in &projection.extensions {
                if observed.contains(bundle.as_str()) {
                    output.extensions.push(h::ExtensionState {
                        bundle: bundle.clone(),
                        value: Some(json(&mut reply, value)?),
                    });
                }
            }
        }
        if selected
            .iter()
            .any(|path| *path == "messages" || path.starts_with("messages."))
        {
            let range = range.unwrap_or_default();
            let rows = &view.messages;
            let index = |id: &str| {
                let id = parse(id)?;
                rows.iter()
                    .position(|row| row.id == id)
                    .ok_or_else(|| invalid("message range endpoint not found"))
            };
            let mut start = range
                .after_message_id
                .as_deref()
                .map(index)
                .transpose()?
                .map_or(0, |i| i + 1);
            let end = range
                .before_message_id
                .as_deref()
                .map(index)
                .transpose()?
                .unwrap_or(rows.len());
            if start > end {
                return Err(invalid("reversed message range"));
            }
            if range.tail != 0 {
                if range.limit != 0
                    || range.before_message_id.is_some()
                    || range.after_message_id.is_some()
                    || page.as_ref().is_some_and(|page| page.limit != 0)
                {
                    return Err(invalid("tail requires an otherwise unbounded range"));
                }
                start = end.saturating_sub(range.tail as usize);
            }
            let (offset, max, key) = cursor(
                page.as_ref(),
                &(
                    &self.bundle,
                    &session,
                    projection.last_seq,
                    &field_mask,
                    &range,
                    &observe_bundles,
                ),
            )?;
            let mut next = start.saturating_add(offset);
            if next > end {
                return Err(invalid("cursor past message range"));
            }
            let stop = end.min(next.saturating_add(max.min(limit(range.limit))));
            while next < stop {
                let checkpoint = reply.attachments.len();
                let row = &rows[next];
                let mut projected = projected_message(&mut reply, row, &selected)?;
                if projected
                    .message
                    .as_ref()
                    .is_some_and(|message| message.encoded_len() > HOST_MESSAGE_BYTES / 8)
                    && let Some(message) = projected.message.take()
                {
                    let encoded = Packet::<_, Attachment>::new(message)
                        .encode(call.options.encoding)?
                        .message;
                    let media = if call.options.encoding == ENCODING_PROTOJSON {
                        MEDIA_JSON
                    } else {
                        MEDIA_OPAQUE
                    };
                    projected.message_body = Some(reply.attach(Attachment::Slab(Slab::new(
                        media,
                        encoded.into_boxed_slice(),
                    )))?);
                }
                output.messages.push(projected);
                output.next_cursor = next_cursor(key, next + 1 - start, end - start);
                reply.message.projection = Some(output);
                let does_fit = fits(
                    call.options.encoding,
                    &reply.message,
                    reply.message.encoded_len(),
                )?;
                output = reply
                    .message
                    .projection
                    .take()
                    .unwrap_or_else(|| unreachable!("assembled projection"));
                if !does_fit {
                    output.messages.pop();
                    reply.attachments.truncate(checkpoint);
                    if output.messages.is_empty() {
                        return Err(error(
                            STATUS_RESOURCE_EXHAUSTED,
                            "transcript message contains too many parts",
                        ));
                    }
                    break;
                }
                next += 1;
            }
            output.next_cursor = next_cursor(key, next - start, end - start);
        }
        reply.message.projection = Some(output);
        Ok(reply)
    }

    async fn read_extension_state(
        &self,
        _: &Incoming,
        req: Request<h::ReadExtensionStateRequest>,
    ) -> Response<h::ReadExtensionStateResponse> {
        let session = parse(&req.message.session)?;
        let projection = self
            .host
            .session_store()
            .read_projection(session)
            .await
            .map_err(host_error)?;
        let bundle = if req.message.bundle.is_empty() {
            &self.bundle
        } else {
            &req.message.bundle
        };
        let mut reply = Packet::new(h::ReadExtensionStateResponse {
            value: None,
            revision: projection.last_seq,
        });
        if let Some(value) = projection.extensions.get(bundle) {
            reply.message.value = Some(json(
                &mut reply,
                &select_json(value.clone(), req.message.field_mask.as_ref())?,
            )?);
        }
        Ok(reply)
    }

    async fn session_metadata(
        &self,
        _: &Incoming,
        req: Request<w::SessionRef>,
    ) -> Response<h::SessionMetadataResponse> {
        let metadata = self
            .host
            .session_store()
            .session_metadata(parse(&req.message.session)?)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::SessionMetadataResponse, _>::default();
        reply.message.metadata = metadata
            .map(|value| summary(&mut reply, value))
            .transpose()?;
        Ok(reply)
    }

    async fn runtime_owner_id(
        &self,
        _: &Incoming,
        _: Request<w::Empty>,
    ) -> Response<h::RuntimeOwnerIdResponse> {
        Ok(Packet::new(h::RuntimeOwnerIdResponse {
            owner_run_id: self
                .host
                .session_store()
                .runtime_owner_id()
                .map(|id| id.as_uuid().to_string()),
        }))
    }

    async fn find_sessions_with_extension(
        &self,
        _: &Incoming,
        req: Request<h::FindSessionsWithExtensionRequest>,
    ) -> Response<h::FindSessionsWithExtensionResponse> {
        let h::FindSessionsWithExtensionRequest { bundle, kind, page } = req.message;
        let mut sessions = self
            .host
            .session_store()
            .find_sessions_with_extension(&bundle, &kind)
            .await
            .map_err(host_error)?;
        sessions.sort_unstable();
        let (offset, max, key) = cursor(page.as_ref(), &(&self.bundle, &bundle, &kind))?;
        let total = sessions.len();
        Ok(Packet::new(h::FindSessionsWithExtensionResponse {
            sessions: sessions
                .into_iter()
                .skip(offset)
                .take(max)
                .map(|id| id.to_string())
                .collect(),
            next_cursor: next_cursor(key, offset.saturating_add(max), total),
        }))
    }

    async fn stage_extension_event(
        &self,
        call: &Incoming,
        req: Request<h::StageExtensionEventRequest>,
    ) -> Response<w::Empty> {
        let msg = &req.message;
        let stage = call
            .event_stager(msg.staging_token)
            .ok_or_else(|| error(STATUS_PERMISSION_DENIED, "invalid staging scope"))?;
        if msg.bundle != self.bundle {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                "cannot stage a foreign extension event",
            ));
        }
        let on_commit = msg
            .receipt_id
            .map(|receipt| call.commit_receipt(receipt, msg.staging_token))
            .transpose()?;
        stage(
            p::Event::Extension {
                session: parse(&msg.target_session)?,
                bundle: msg.bundle.clone(),
                kind: msg.kind.clone(),
                payload: body(&req, &msg.payload)?,
            },
            on_commit,
        )
        .map_err(host_error)?;
        Ok(Packet::default())
    }

    async fn append_batch(
        &self,
        call: &Incoming,
        req: Request<h::AppendBatchRequest>,
    ) -> Response<h::AppendBatchResponse> {
        let msg = &req.message;
        check_write_count(
            msg.expect
                .len()
                .saturating_add(msg.events.len())
                .saturating_add(msg.acquire.len())
                .saturating_add(msg.release.len()),
        )?;
        let mut grants = Vec::new();
        let mut events = Vec::new();
        for write in &msg.events {
            let session = parse(&write.session)?;
            let event = decode_event(&req, session, required(write.event.clone(), "event")?)?;
            match (&event, &write.capability) {
                (p::Event::Extension { bundle, .. }, Some(token)) if bundle != &self.bundle => {
                    grants.push((token.token, event.clone()))
                }
                (p::Event::Extension { bundle, .. }, None) if bundle != &self.bundle => {
                    return Err(error(
                        STATUS_PERMISSION_DENIED,
                        "foreign event requires a prepared capability",
                    ));
                }
                (_, Some(_)) => return Err(invalid("unexpected prepared capability")),
                _ => {}
            }
            events.push((session, event));
        }
        let mut acquire = Vec::new();
        for entry in &msg.acquire {
            let claim = storage::decode_claim(&req, entry)?;
            self.check_claim_request(&claim)?;
            acquire.push(claim);
        }
        let mut release = Vec::new();
        for entry in &msg.release {
            let lease = storage::decode_lease(&req, entry)?;
            self.check_claim_lease(&lease).await?;
            release.push(lease);
        }
        let batch = abi::AppendBatch {
            fence: self.fence(msg.fence.as_ref()).await?,
            expect: msg
                .expect
                .iter()
                .map(|entry| Ok((parse(&entry.session)?, p::EventSeq(entry.seq))))
                .collect::<Result<_>>()?,
            events,
            acquire,
            release,
        };
        self.consume_prepared(call, &grants)?;
        let result = self
            .host
            .session_store()
            .append_batch(batch)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::AppendBatchResponse, _>::default();
        for item in &result.envelopes {
            let wire = bounded_envelope(&mut reply, item)?;
            reply.message.envelopes.push(wire);
        }
        for item in result.acquired {
            let wire = storage::encode_lease(&mut reply, item)?;
            reply.message.acquired.push(wire);
        }
        Ok(reply)
    }

    async fn project_changes(
        &self,
        call: &Incoming,
        req: Request<h::ProjectChangesRequest>,
    ) -> Response<h::ProjectChangesResponse> {
        let h::ProjectChangesRequest {
            project,
            since_millis,
            limit: requested,
            exclude_session,
            page,
        } = req.message;
        let requested = if requested == 0 {
            200
        } else {
            requested.min(200)
        };
        let changes = self
            .host
            .session_store()
            .project_changes(
                parse(&project)?,
                since_millis,
                requested as usize,
                exclude_session.as_deref().map(parse).transpose()?,
            )
            .await
            .map_err(host_error)?;
        let (offset, max, key) = cursor(
            page.as_ref(),
            &(
                &self.bundle,
                project,
                since_millis,
                requested,
                exclude_session,
            ),
        )?;
        let total = changes.sessions.len().max(changes.files.len());
        let mut sessions = changes.sessions.into_iter().skip(offset);
        let mut files = changes.files.into_iter().skip(offset);
        let mut reply = h::ProjectChangesResponse::default();
        for next in offset..total.min(offset.saturating_add(max)) {
            let old_sessions = reply.sessions.len();
            let old_files = reply.files.len();
            if let Some(entry) = sessions.next() {
                reply.sessions.push(h::ProjectSessionChange {
                    session: entry.session.to_string(),
                    updated_millis: entry.updated_ms,
                });
            }
            if let Some(entry) = files.next() {
                reply.files.push(h::ProjectFileChange {
                    path: entry.path.into_bytes(),
                    session: entry.session.to_string(),
                    changed_millis: entry.changed_ms,
                    created: entry.created,
                });
            }
            reply.next_cursor = next_cursor(key, next + 1, total);
            if !fits(call.options.encoding, &reply, reply.encoded_len())? {
                if next == offset {
                    return Err(error(
                        STATUS_RESOURCE_EXHAUSTED,
                        "project change exceeds the message bound",
                    ));
                }
                reply.sessions.truncate(old_sessions);
                reply.files.truncate(old_files);
                reply.next_cursor = next_cursor(key, next, total);
                break;
            }
        }
        Ok(Packet::new(reply))
    }

    async fn allowed_workspace_roots(
        &self,
        _: &Incoming,
        _: Request<w::Empty>,
    ) -> Response<h::AllowedWorkspaceRootsResponse> {
        let roots = self
            .host
            .session_store()
            .allowed_workspace_roots()
            .await
            .map_err(host_error)?;
        Ok(Packet::new(h::AllowedWorkspaceRootsResponse {
            roots: roots.iter().map(|root| path_bytes(root)).collect(),
        }))
    }
}

fn check_write_count(count: usize) -> Result<()> {
    if count > PAGE_ITEMS {
        return Err(error(
            STATUS_RESOURCE_EXHAUSTED,
            "too many append operations",
        ));
    }
    Ok(())
}

pub(super) fn bounded_envelope<M>(
    packet: &mut Request<M>,
    item: &p::Envelope,
) -> Result<w::Envelope> {
    let checkpoint = packet.attachments.len();
    let mut result = envelope(packet, item)?;
    // A large event remains a single replay record, with its body out of band.
    if result.encoded_len() > INLINE_TEXT_BYTES
        || serde_json::to_vec(&result)
            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?
            .len()
            > INLINE_TEXT_BYTES
    {
        packet.attachments.truncate(checkpoint);
        let kind = event_kind(
            result
                .event
                .as_ref()
                .unwrap_or_else(|| unreachable!("encoded event")),
        );
        result.event = Some(attached_event(packet, kind, &item.event)?);
    }
    Ok(result)
}

fn projected_message<M>(
    packet: &mut Request<M>,
    row: &p::MessageProjection,
    selected: &HashSet<&str>,
) -> Result<h::ProjectedMessage> {
    use p::PartProjection::*;
    use w::message_part::Content;
    let mut parts = Vec::new();
    for part in &row.parts {
        let content = match part {
            Text { text: value, .. }
                if selected.contains("messages") || selected.contains("messages.text") =>
            {
                let (inline, body) = text(packet, value)?;
                body.map_or(Content::Text(inline), Content::TextBody)
            }
            Reasoning {
                text: value,
                reason,
                provider_data,
                ..
            } if selected.contains("messages.reasoning") => {
                let (text, text_body) = text(packet, value)?;
                Content::Reasoning(w::ReasoningPart {
                    text,
                    text_body,
                    reason: reason.clone(),
                    provider_data: provider_data
                        .as_ref()
                        .map(|value| json(packet, value))
                        .transpose()?,
                })
            }
            Tool {
                call, name, state, ..
            } if selected.contains("messages")
                || selected.contains("messages.tools")
                || selected.contains("messages.tool_bodies") =>
            {
                Content::Tool(w::ToolPart {
                    call_id: call.to_string(),
                    name: name.0.clone(),
                    state: Some(tool_state(
                        packet,
                        state,
                        selected.contains("messages.tool_bodies"),
                    )?),
                    ..Default::default()
                })
            }
            _ => continue,
        };
        parts.push(w::MessagePart {
            part_id: part.id().to_string(),
            content: Some(content),
        });
    }
    Ok(h::ProjectedMessage {
        message: Some(w::Message {
            message_id: row.id.to_string(),
            role: role(row.role),
            parts,
            agent: row.agent.as_ref().map(|agent| agent.0.clone()),
            model: row.model.as_ref().map(model),
            last_step_start: row.last_step_start.map(|offset| offset as u64),
            finish: row.finish.map_or(0, finish),
            tokens: row.tokens.map(usage),
            ..Default::default()
        }),
        created_millis: row.time_created,
        updated_millis: row.time_updated,
        config_generation: row.config_generation.map(|generation| generation.get()),
        finish_cause: row.cause.map_or(0, cause),
        folded_parts: row.folded_parts as u64,
        ..Default::default()
    })
}
