use super::*;
use abi::HostEventBus as _;
use hya_native_v3_wire::domain as p;
use hya_native_v3_wire::wire::stream;
use std::collections::{HashMap, VecDeque};
use tokio::sync::broadcast::{Receiver, error::RecvError};

pub(super) fn kind(event: &p::Event) -> &'static str {
    use p::Event::*;
    match event {
        SessionCreated { .. } => "session_created",
        InitialContextRecorded { .. } => "initial_context_recorded",
        InitialContextInvalidated { .. } => "initial_context_invalidated",
        SessionAgentModelOverrideSet { .. } => "session_agent_model_override_set",
        SessionPermissionModeSet { .. } => "session_permission_mode_set",
        SessionTitled { .. } => "session_titled",
        SessionMetadataSet { .. } => "session_metadata_set",
        SessionArchived { .. } => "session_archived",
        SessionUnarchived { .. } => "session_unarchived",
        SessionEphemeralSet { .. } => "session_ephemeral_set",
        AgentSwitched { .. } => "agent_switched",
        ModelSwitched { .. } => "model_switched",
        CommandExecuted { .. } => "command_executed",
        MessageStarted { .. } => "message_started",
        TurnBindingRecorded { .. } => "turn_binding_recorded",
        UserPromptContextRecorded { .. } => "user_prompt_context_recorded",
        MessageFinished { .. } => "message_finished",
        PartDeleted { .. } => "part_deleted",
        StepStarted { .. } => "step_started",
        StepFinished { .. } => "step_finished",
        PermissionBatchDecided { .. } => "permission_batch_decided",
        PermissionGrantIssued { .. } => "permission_grant_issued",
        PermissionGrantBudgetChanged { .. } => "permission_grant_budget_changed",
        PermissionGrantRevoked { .. } => "permission_grant_revoked",
        TextStart { .. } => "text_start",
        TextDelta { .. } => "text_delta",
        TextReplace { .. } => "text_replace",
        TextEnd { .. } => "text_end",
        ReasoningStart { .. } => "reasoning_start",
        ReasoningDelta { .. } => "reasoning_delta",
        ReasoningEnd { .. } => "reasoning_end",
        ReasoningReplace { .. } => "reasoning_replace",
        ToolInputStart { .. } => "tool_input_start",
        ToolInputDelta { .. } => "tool_input_delta",
        ToolCallRequested { .. } => "tool_call_requested",
        ToolResult { .. } => "tool_result",
        ToolError { .. } => "tool_error",
        ToolPartUpdated { .. } => "tool_part_updated",
        ContextCompacted { .. } => "context_compacted",
        SessionForked { .. } => "session_forked",
        UsageRecorded { .. } => "usage_recorded",
        TodosUpdated { .. } => "todos_updated",
        FilesChanged { .. } => "files_changed",
        FilesObserved { .. } => "files_observed",
        SessionReverted { .. } => "session_reverted",
        SessionUnreverted { .. } => "session_unreverted",
        Error { .. } => "error",
        Extension { .. } => "extension",
    }
}

struct Filter {
    sessions: HashSet<p::SessionId>,
    kinds: HashSet<String>,
    owners: HashSet<String>,
}

impl Filter {
    fn matches(&self, entry: &p::Envelope) -> bool {
        (self.sessions.is_empty()
            || entry
                .event
                .session()
                .is_some_and(|id| self.sessions.contains(&id)))
            && (self.kinds.is_empty() || self.kinds.contains(kind(&entry.event)))
            && (self.owners.is_empty()
                || matches!(&entry.event, p::Event::Extension { bundle, .. } if self.owners.contains(bundle)))
    }
}

impl event_bus::Handler<Incoming, Attachment> for Services {
    async fn subscribe(
        &self,
        call: &Incoming,
        req: Request<h::SubscribeRequest>,
    ) -> Response<h::SubscribeResponse> {
        let selectors = req.message.filter.unwrap_or_default();
        let filter = Arc::new(Filter {
            sessions: selectors
                .sessions
                .iter()
                .map(|s| parse(s))
                .collect::<Result<_>>()?,
            kinds: selectors.event_kinds.into_iter().collect(),
            owners: selectors.owner_bundles.into_iter().collect(),
        });
        let replay = req
            .message
            .after_seq
            .map(|after| {
                let mut sessions = filter.sessions.iter().copied();
                let session = sessions
                    .next()
                    .filter(|_| sessions.next().is_none())
                    .ok_or_else(|| invalid("event replay requires exactly one session"))?;
                Ok::<_, CallError>((session, after))
            })
            .transpose()?;
        let delivery = match w::DeliveryClass::try_from(req.message.delivery_class) {
            Ok(w::DeliveryClass::LosslessOrdered) => DELIVERY_LOSSLESS_ORDERED,
            Ok(w::DeliveryClass::Conflatable) => DELIVERY_CONFLATABLE,
            Ok(w::DeliveryClass::Droppable) => DELIVERY_DROPPABLE,
            _ => return Err(invalid("a delivery class is required")),
        };
        let receiver = if let Some(source) = &self.events {
            let filter = Arc::clone(&filter);
            source(Arc::new(move |entry| filter.matches(entry))).map_err(host_error)?
        } else {
            self.host.event_bus().subscribe().map_err(host_error)?
        };
        let mut stream = Observations {
            receiver,
            filter,
            replay,
            catching_up: replay.is_some(),
            delivery,
            host: Arc::clone(&self.host),
        };
        if call.require_counted().is_ok() {
            loop {
                let items = tokio::select! {
                    _ = call.cancelled() => return Err(STATUS_CANCELLED.into()),
                    result = stream.next() => result?,
                };
                if items.is_empty() {
                    return Ok(Packet::default());
                }
                for entry in items {
                    frame(call, observer(&entry)?).await?;
                }
            }
        }

        let session_byte_cap = match req.message.session_byte_cap {
            0 => 1024 * 1024,
            cap if (4096..=16 * 1024 * 1024).contains(&cap) => cap,
            _ => {
                return Err(invalid(
                    "event conduit session_byte_cap must be 4096..=16777216",
                ));
            }
        };
        let encoding = call.options.encoding;
        let id = call.start_event_conduit(
            ConduitConfig {
                struct_size: size_of::<ConduitConfig>() as u32,
                direction: HOST_TO_BUNDLE,
                delivery_class: delivery,
                record_kind: CONDUIT_RECORD_DATA,
                session_byte_cap,
                global_byte_cap: session_byte_cap * 4,
                session_record_cap: 256,
                global_record_cap: 1024,
            },
            move |conduit| async move {
                let result = tokio::select! {
                    _ = conduit.wait_closed() => Ok(()),
                    result = stream.pump(&conduit, encoding) => result,
                };
                if let Err(error) = result {
                    tracing::debug!(%error, "native event conduit closed");
                }
            },
        )?;
        Ok(Packet::new(h::SubscribeResponse {
            conduit: Some(w::ConduitRef {
                id,
                conduit_cap: session_byte_cap,
                max_record_bytes: session_byte_cap - size_of::<ConduitRecordHeader>() as u64,
            }),
        }))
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

struct Observations {
    receiver: Receiver<p::Envelope>,
    filter: Arc<Filter>,
    replay: Option<(p::SessionId, u64)>,
    catching_up: bool,
    delivery: u32,
    host: Arc<dyn abi::HostRuntime>,
}

impl Observations {
    async fn next(&mut self) -> Result<Vec<p::Envelope>> {
        let mut output = Vec::new();
        if self.catching_up
            && let Some((session, mut cursor)) = self.replay
        {
            loop {
                let entries = self
                    .host
                    .session_store()
                    .read_events(session, Some(p::EventSeq(cursor)), Some(PAGE_ITEMS))
                    .await
                    .map_err(host_error)?;
                self.catching_up = entries.len() == PAGE_ITEMS;
                if let Some(entry) = entries.last() {
                    cursor = entry.seq.0;
                    self.replay = Some((session, cursor));
                }
                output.extend(
                    entries
                        .into_iter()
                        .filter(|entry| self.filter.matches(entry)),
                );
                if !output.is_empty() {
                    return Ok(output);
                }
                if !self.catching_up {
                    break;
                }
            }
        }
        loop {
            let event = if output.is_empty() {
                self.receiver.recv().await
            } else {
                match self.receiver.try_recv() {
                    Ok(entry) => Ok(entry),
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                        Err(RecvError::Lagged(n))
                    }
                    Err(_) => break,
                }
            };
            match event {
                Ok(entry) if self.filter.matches(&entry) => {
                    if let Some((session, cursor)) = self.replay.as_mut()
                        && entry.seq.0 != 0
                        && entry.event.session() == Some(*session)
                    {
                        if entry.seq.0 <= *cursor {
                            continue;
                        }
                        *cursor = entry.seq.0;
                    }
                    output.push(entry);
                    if output.len() == PAGE_ITEMS {
                        break;
                    }
                }
                Ok(_) => {}
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(_)) if self.delivery == DELIVERY_DROPPABLE => {}
                Err(RecvError::Lagged(_)) => {
                    return Err(error(
                        STATUS_DATA_LOSS,
                        "event stream lagged; resume from the last durable sequence",
                    ));
                }
            }
        }
        Ok(output)
    }

    async fn pump(&mut self, conduit: &super::super::Conduit, encoding: u32) -> Result<()> {
        let mut sessions = HashMap::new();
        let mut keys = HashMap::new();
        let mut batch = VecDeque::new();
        loop {
            let events = self.next().await?;
            if events.is_empty() {
                return Ok(());
            }
            for event in events {
                let next = sessions.len() as u64 + 1;
                let session = *sessions.entry(event.event.session()).or_insert(next);
                let next = keys.len() as u64 + 1;
                let key = *keys.entry(kind(&event.event)).or_insert(next);
                let Packet {
                    message,
                    attachments,
                } = observer(&event)?;
                let record = Packet::<_, ()>::new(stream::ObserverRecord {
                    event: Some(message),
                    attachments: attachments
                        .into_iter()
                        .map(|item| {
                            let (media, data) = match item {
                                Attachment::Bytes { media, data } => (media, data),
                                Attachment::Slab(slab) => (slab.media(), slab.bytes().to_vec()),
                            };
                            stream::ObserverAttachment { media, data }
                        })
                        .collect(),
                })
                .encode(encoding)?
                .message;
                if record.len() + size_of::<ConduitRecordHeader>()
                    > conduit.config().session_byte_cap as usize
                {
                    if self.delivery == DELIVERY_DROPPABLE {
                        continue;
                    }
                    return Err(error(
                        STATUS_RESOURCE_EXHAUSTED,
                        "event exceeds conduit record capacity",
                    ));
                }
                batch.push_back(super::super::ConduitItem {
                    header: ConduitRecordHeader {
                        kind: CONDUIT_RECORD_DATA,
                        session_id: session,
                        seq: event.seq.0,
                        conflation_key: key,
                        header_size: size_of::<ConduitRecordHeader>() as u32,
                        flags: 0,
                        stream_id: 0,
                        slab_id: 0,
                        slab_offset: 0,
                        payload_len: record.len(),
                    },
                    payload: Some(Slab::new(MEDIA_OPAQUE, record.into_boxed_slice())),
                });
            }
            while let Some(item) = batch.front() {
                if self.delivery != DELIVERY_DROPPABLE {
                    conduit.wait_writable(item).await?;
                }
                let (status, _) = conduit.push_batch(&mut batch);
                if status != STATUS_OK && status != STATUS_TRY_AGAIN {
                    return Err(status.into());
                }
            }
        }
    }
}

fn observer(entry: &p::Envelope) -> Response<stream::ObserverEvent> {
    let mut reply = Packet::<stream::ObserverEvent, _>::default();
    reply.message.envelope = Some(bounded_envelope(&mut reply, entry)?);
    Ok(reply)
}
