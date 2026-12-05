use std::{
    collections::HashMap,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::tool::{
    ToolError,
    handle::ArtifactPlane,
    post_write::{PostWriteNormalizer, PostWriteOutcome},
    rewrite::{RewriteCtx, Rewriter},
};
use crate::tool_loader::{
    Attachment, HOST_MESSAGE_BYTES, HostRpc, Incoming, Payload, Reply, decode_v3_event,
    encode_v3_message,
};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{
    Event, Message, MessageId, Part, PartId, Role, ToolPartState,
    context::ReasoningReplayPolicy,
    context_tokens::{TokenAccounting, TokenAccountingMode},
};
use hya_native_v3_wire::{
    dispatch::{
        bundle::{post_write, rewriter},
        host::rewrite_host,
    },
    ffi::*,
    rpc::{CallError, Packet},
    wire::{self as w, bundle as b, host as h},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{Peer, scope_token};

struct ReverseCall {
    incoming: Incoming,
    request: Payload,
    reply: oneshot::Sender<Reply>,
}

#[derive(Default)]
pub(super) struct Scopes(Mutex<HashMap<u64, mpsc::Sender<ReverseCall>>>);

impl Scopes {
    pub(super) fn offer(self: &Arc<Self>, mut rpc: HostRpc) -> HostRpc {
        let scopes = self.clone();
        let next = rpc.dispatch.take();
        rpc.interfaces.push((
            "hya.native.v3.host.RewriteHost",
            rewrite_host::ID,
            rewrite_host::REVISION,
        ));
        rpc.dispatch = Some(Arc::new(move |call, packet| {
            let sender = scopes
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&call.options.context_token)
                .cloned();
            let next = next.clone();
            Box::pin(async move {
                if call.options.interface_id != rewrite_host::ID {
                    return match next {
                        Some(next) => next(call, packet).await,
                        None => Reply::new(STATUS_UNIMPLEMENTED, Vec::new()),
                    };
                }
                let Some(sender) = sender else {
                    return Reply::new(STATUS_PERMISSION_DENIED, Vec::new());
                };
                if packet.message.len() > HOST_MESSAGE_BYTES {
                    return Reply::new(STATUS_RESOURCE_EXHAUSTED, Vec::new());
                }
                let (reply, wait) = oneshot::channel();
                tokio::select! {
                    () = call.cancelled() => Reply::new(STATUS_CANCELLED, Vec::new()),
                    result = async {
                        sender.send(ReverseCall { incoming: call.clone(), request: packet, reply }).await.ok()?;
                        wait.await.ok()
                    } => result.unwrap_or_else(|| Reply::new(STATUS_CANCELLED, Vec::new())),
                }
            })
        }));
        rpc
    }
}

struct ScopeGuard<'a> {
    scopes: &'a Scopes,
    token: u64,
}

impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        self.scopes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.token);
    }
}

pub(super) struct NativeRewriter {
    pub(super) peer: Peer,
    pub(super) handle: u64,
    pub(super) scopes: Arc<Scopes>,
}

impl Rewriter for NativeRewriter {
    fn before_round<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
        Box::pin(async move { self.run(cx, false).await })
    }
    fn rewrite_now<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
        Box::pin(async move { self.run(cx, true).await })
    }
}

impl NativeRewriter {
    async fn run(&self, cx: RewriteCtx<'_>, manual: bool) -> Result<bool, ToolError> {
        let token = scope_token();
        let (send, mut requests) = mpsc::channel(8);
        self.scopes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token, send);
        let _scope = ScopeGuard {
            scopes: &self.scopes,
            token,
        };
        let context = Some(b::RewriteContext {
            session: cx.session.to_string(),
            message_id: cx.message.to_string(),
            model: Some(crate::tool_loader::wire_model_ref(cx.model)),
            max_context: cx.window.map(|window| u64::from(window.max_context)),
            usage_reporting: cx.window.is_some_and(|window| window.usage_reporting),
            sends_tool_images: cx.window.is_some_and(|window| window.sends_tool_images),
            reasoning_replay: match cx.window.map(|window| window.reasoning_replay) {
                None => w::ReasoningReplay::Unspecified,
                Some(ReasoningReplayPolicy::None) => w::ReasoningReplay::None,
                Some(ReasoningReplayPolicy::ProviderData) => w::ReasoningReplay::ProviderData,
                Some(ReasoningReplayPolicy::SignedCurrentTurn) => {
                    w::ReasoningReplay::SignedCurrentTurn
                }
                Some(ReasoningReplayPolicy::ReasoningContent) => {
                    w::ReasoningReplay::ReasoningContent
                }
                Some(ReasoningReplayPolicy::GoogleThought) => w::ReasoningReplay::GoogleThought,
            } as i32,
            overhead_tokens: cx.overhead_tokens as u64,
            pressure_used: cx.pressure.map(|pressure| pressure.used),
            pressure_threshold: cx.pressure.map(|pressure| pressure.threshold),
            workdir: cx.workdir.as_os_str().as_bytes().to_vec(),
            token_accounting: match cx.token_accounting {
                TokenAccountingMode::Auto => b::TokenAccounting::Auto,
                TokenAccountingMode::Provider => b::TokenAccounting::Provider,
                TokenAccountingMode::Estimate => b::TokenAccounting::Estimate,
            } as i32,
            projection_revision: cx.projection.last_seq,
            rewrite_token: token,
        });
        let call = async {
            // The call's context token authorizes only the local rewrite dispatcher.
            if manual {
                let (call, client, encoding) = self
                    .peer
                    .start_async(
                        rewriter::REWRITE_NOW,
                        Packet::new(b::RewriteNowRequest {
                            handle: self.handle,
                            context,
                        }),
                        None,
                        token,
                    )
                    .await?;
                self.peer
                    .finish_with::<b::RewriteNowResponse>(&client, encoding, call, None)
                    .await
                    .map(|reply| reply.message.log_changed)
            } else {
                let (call, client, encoding) = self
                    .peer
                    .start_async(
                        rewriter::BEFORE_ROUND,
                        Packet::new(b::BeforeRoundRequest {
                            handle: self.handle,
                            context,
                        }),
                        None,
                        token,
                    )
                    .await?;
                self.peer
                    .finish_with::<b::BeforeRoundResponse>(&client, encoding, call, None)
                    .await
                    .map(|reply| reply.message.log_changed)
            }
        };
        tokio::pin!(call);
        let state = RewriteState {
            cx,
            token,
            bundle: &self.peer.bundle,
            data: tokio::sync::Mutex::new(RewriteData::default()),
        };
        let claimed = loop {
            tokio::select! {
                biased;
                result = &mut call => break result.map_err(|error| ToolError::Other(error.to_string()))?,
                Some(reverse) = requests.recv() => {
                    let call = reverse.incoming;
                    let options = call.options;
                    // Measure lists every part and ReadTranscript's smallest page is
                    // one whole message, so these replies grow with the transcript
                    // and are exempt from the control-message cap.
                    let result = rewrite_host::dispatch(&state, &call, rewrite_host::REVISION,
                        options.method_id, options.encoding, reverse.request).await;
                    let _ = reverse.reply.send(Reply::from(result));
                }
            }
        };
        let data = state.data.into_inner();
        let changed = !data.events.is_empty();
        if claimed != changed || (changed && !data.completed) {
            return Err(ToolError::Other(
                "native rewrite did not complete its staged events".into(),
            ));
        }
        if changed {
            cx.log.append(cx.session, data.events).await?;
            if let (Some(hook), Some(tokens)) = (cx.hooks, data.after_tokens) {
                hook.after(cx.session, tokens).await;
            }
        }
        Ok(changed)
    }
}

struct RewriteState<'a> {
    cx: RewriteCtx<'a>,
    token: u64,
    bundle: &'a str,
    data: tokio::sync::Mutex<RewriteData>,
}

#[derive(Default)]
struct RewriteData {
    messages: Option<Vec<Message>>,
    events: Vec<Event>,
    completed: bool,
    after_tokens: Option<usize>,
}

impl RewriteState<'_> {
    async fn messages<'a>(&self, data: &'a mut RewriteData) -> Result<&'a [Message], CallError> {
        if data.messages.is_none() {
            let messages = self
                .cx
                .transcript
                .messages(self.cx.projection)
                .await
                .map_err(|error| CallError {
                    code: STATUS_INTERNAL,
                    message: error.to_string(),
                    detail: Vec::new(),
                })?;
            data.messages = Some(messages);
        }
        Ok(data.messages.as_deref().unwrap_or_default())
    }

    fn check(&self, token: u64) -> Result<(), CallError> {
        if token != self.token {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        Ok(())
    }

    fn check_session(&self, session: &str) -> Result<(), CallError> {
        if !session
            .parse::<hya_native_v3_wire::domain::SessionId>()
            .is_ok_and(|id| id == self.cx.session)
        {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        Ok(())
    }
}

impl rewrite_host::Handler<Incoming, Attachment> for RewriteState<'_> {
    async fn measure(
        &self,
        _: &Incoming,
        input: Packet<h::MeasureRequest, Attachment>,
    ) -> Result<Packet<h::MeasureResponse, Attachment>, CallError> {
        self.check(input.message.rewrite_token)?;
        let mut data = self.data.lock().await;
        let messages = self.messages(&mut data).await?;
        let tokens = TokenAccounting::new(self.cx.token_accounting).with_tool_images(
            self.cx
                .window
                .is_some_and(|window| window.sends_tool_images),
        );
        let messages = messages
            .iter()
            .map(|message| {
                let (role, parts) = match message {
                    Message::System { .. } => (w::MessageRole::System, &[][..]),
                    Message::User { parts, .. } => (w::MessageRole::User, parts.as_slice()),
                    Message::Assistant { parts, .. } => {
                        (w::MessageRole::Assistant, parts.as_slice())
                    }
                };
                let sizes = parts
                    .iter()
                    .map(|part| {
                        let (id, bytes, kind, tool) = match part {
                            Part::Text { id, text } => (id, text.len(), "text", None),
                            Part::Reasoning { id, text, .. } => (id, text.len(), "reasoning", None),
                            Part::Media { id, data, .. } => (id, data.len(), "media", None),
                            Part::Tool {
                                id, name, state, ..
                            } => (
                                id,
                                match state {
                                    ToolPartState::Completed { output, .. } => json_size(output)?,
                                    _ => 0,
                                },
                                "tool",
                                Some(name.to_string()),
                            ),
                        };
                        Ok(h::RewritePartSize {
                            part_id: id.to_string(),
                            bytes: bytes as u64,
                            kind: kind.into(),
                            tool,
                        })
                    })
                    .collect::<Result<Vec<_>, CallError>>()?;
                Ok(h::RewriteMessageSize {
                    message_id: message.id().to_string(),
                    role: role as i32,
                    tokens: tokens.estimate(std::slice::from_ref(message)) as u64,
                    parts: sizes,
                })
            })
            .collect::<Result<_, CallError>>()?;
        Ok(Packet::new(h::MeasureResponse {
            messages,
            projection_revision: self.cx.projection.last_seq,
        }))
    }

    async fn read_transcript(
        &self,
        _: &Incoming,
        input: Packet<h::ReadTranscriptRequest, Attachment>,
    ) -> Result<Packet<h::ReadTranscriptResponse, Attachment>, CallError> {
        self.check_session(&input.message.session)?;
        let mut data = self.data.lock().await;
        let messages = self.messages(&mut data).await?;
        let range = input.message.range.unwrap_or_default();
        if range.tail != 0
            && (range.limit != 0
                || range.before_message_id.is_some()
                || range.after_message_id.is_some())
        {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let page = input.message.page.unwrap_or_default();
        let start = if range.tail != 0 {
            messages.len().saturating_sub(range.tail as usize)
        } else if let Some(after) = range.after_message_id {
            position(messages, &after)? + 1
        } else {
            0
        };
        let end = range
            .before_message_id
            .as_deref()
            .map(|id| position(messages, id))
            .transpose()?
            .unwrap_or(messages.len());
        if start > end {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let offset = if page.cursor.is_empty() {
            start
        } else {
            let bytes = page
                .cursor
                .try_into()
                .map_err(|_| STATUS_INVALID_ARGUMENT)?;
            usize::try_from(u64::from_le_bytes(bytes)).map_err(|_| STATUS_INVALID_ARGUMENT)?
        };
        if !(start..=end).contains(&offset) {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let limit = [page.limit, range.limit, 64]
            .into_iter()
            .filter(|limit| *limit != 0)
            .min()
            .unwrap_or(64);
        let stop = end.min(offset + limit as usize);
        let selected = match input
            .message
            .field_mask
            .as_ref()
            .map(|mask| mask.paths.as_slice())
        {
            None | Some([]) => false,
            Some([path]) if path == "messages" => false,
            Some([path]) if path == "messages.message_id" => true,
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        let mut packet = Packet::new(h::ReadTranscriptResponse {
            projection_revision: self.cx.projection.last_seq,
            next_cursor: if stop < end {
                (stop as u64).to_le_bytes().to_vec()
            } else {
                Vec::new()
            },
            ..Default::default()
        });
        for message in &messages[offset..stop] {
            let message = if selected {
                w::Message {
                    message_id: message.id().to_string(),
                    ..Default::default()
                }
            } else {
                encode_v3_message(&mut packet, message)?
            };
            packet.message.messages.push(message);
        }
        Ok(packet)
    }

    async fn spill(
        &self,
        _: &Incoming,
        input: Packet<h::SpillRequest, Attachment>,
    ) -> Result<Packet<h::SpillResponse, Attachment>, CallError> {
        let request = input.message;
        self.check(request.rewrite_token)?;
        let mut data = self.data.lock().await;
        let messages = self.messages(&mut data).await?;
        let message = &messages[position(messages, &request.message_id)?];
        let part: PartId = request
            .part_id
            .parse()
            .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        let (Message::Assistant { parts, .. } | Message::User { parts, .. }) = message else {
            return Err(STATUS_NOT_FOUND.into());
        };
        let (name, output) = parts
            .iter()
            .find_map(|item| match item {
                Part::Tool {
                    id,
                    name,
                    state: ToolPartState::Completed { output, .. },
                    ..
                } if *id == part => Some((name.to_string(), output)),
                _ => None,
            })
            .ok_or(STATUS_NOT_FOUND)?;
        let (body, mime) = match output {
            serde_json::Value::String(text) => (text.as_bytes().to_vec(), "text/plain"),
            value => (
                serde_json::to_vec(value).map_err(|_| STATUS_INTERNAL)?,
                "application/json",
            ),
        };
        let store = ArtifactPlane.store(self.cx.workdir);
        let artifact = tokio::task::spawn_blocking(move || store.store(&name, mime, &body))
            .await
            .map_err(|_| STATUS_INTERNAL)?
            .map_err(|_| STATUS_INTERNAL)?;
        Ok(Packet::new(h::SpillResponse {
            uri: artifact.handle(),
            bytes: artifact.bytes,
        }))
    }

    async fn append(
        &self,
        _: &Incoming,
        input: Packet<h::AppendRewriteRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        self.check(input.message.rewrite_token)?;
        let mut data = self.data.lock().await;
        if data.completed || data.events.len().saturating_add(input.message.events.len()) > 256 {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        let mut events = Vec::with_capacity(input.message.events.len());
        for item in &input.message.events {
            let event = decode_v3_event(&input, self.cx.session, item.clone())?;
            match &event {
                Event::Extension { bundle, .. } if bundle == self.bundle => {}
                Event::ContextCompacted { .. } => {}
                Event::MessageStarted { role: Role::System, .. } => {}
                Event::MessageFinished { message, role: Role::System, .. } |
                Event::TextStart { message, .. } | Event::TextDelta { message, .. } |
                Event::TextReplace { message, .. } | Event::TextEnd { message, .. }
                    if data.events.iter().chain(&events).any(|event| matches!(event,
                        Event::MessageStarted { message: id, role: Role::System, .. } if id == message)) => {}
                _ => return Err(STATUS_PERMISSION_DENIED.into()),
            }
            events.push(event);
        }
        data.events.extend(events);
        Ok(Packet::new(w::Empty {}))
    }

    async fn complete(
        &self,
        _: &Incoming,
        input: Packet<h::CompleteRewriteRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        self.check(input.message.rewrite_token)?;
        self.data.lock().await.completed = true;
        Ok(Packet::new(w::Empty {}))
    }

    async fn compact_window(
        &self,
        _: &Incoming,
        input: Packet<h::CompactRewriteRequest, Attachment>,
    ) -> Result<Packet<h::CompactWindowResponse, Attachment>, CallError> {
        self.check(input.message.rewrite_token)?;
        let mut packet = Packet::new(h::CompactWindowResponse::default());
        if let Some(models) = self.cx.models {
            let mut data = self.data.lock().await;
            let messages = self.messages(&mut data).await?;
            let marker = models
                .compact_window(self.cx.model, messages)
                .await
                .map_err(|error| CallError {
                    code: STATUS_INTERNAL,
                    message: error.to_string(),
                    detail: Vec::new(),
                })?;
            if let Some(mut marker) = marker {
                if let Some(todos) = self
                    .cx
                    .projection
                    .session
                    .todos
                    .as_deref()
                    .filter(|todos| !todos.is_empty())
                {
                    marker.push_str(
                        "

",
                    );
                    marker.push_str(&hya_native_v3_wire::domain::context::render_todos(todos));
                }
                packet.message.marker_body = Some(packet.attach(Attachment::Bytes {
                    media: MEDIA_TEXT,
                    data: marker.into_bytes(),
                })?);
            }
        }
        Ok(packet)
    }

    async fn before_compaction(
        &self,
        _: &Incoming,
        input: Packet<h::BeforeCompactionRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        self.check_session(&input.message.session)?;
        if let Some(hook) = self.cx.hooks {
            hook.before(self.cx.session, input.message.tokens as usize)
                .await;
        }
        Ok(Packet::new(w::Empty {}))
    }

    async fn after_compaction(
        &self,
        _: &Incoming,
        input: Packet<h::AfterCompactionRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        self.check_session(&input.message.session)?;
        self.data.lock().await.after_tokens = Some(input.message.summary_tokens as usize);
        Ok(Packet::new(w::Empty {}))
    }
}

fn position(messages: &[Message], id: &str) -> Result<usize, CallError> {
    let id: MessageId = id.parse().map_err(|_| STATUS_INVALID_ARGUMENT)?;
    messages
        .iter()
        .position(|message| message.id() == id)
        .ok_or_else(|| STATUS_NOT_FOUND.into())
}

fn json_size(value: &serde_json::Value) -> Result<usize, CallError> {
    if let Some(text) = value.as_str() {
        return Ok(text.len());
    }
    struct Size(usize);
    impl std::io::Write for Size {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0 += data.len();
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut size = Size(0);
    serde_json::to_writer(&mut size, value).map_err(|_| STATUS_INTERNAL)?;
    Ok(size.0)
}

pub(super) struct Normalizer {
    pub(super) peer: Peer,
    pub(super) handle: u64,
}

impl PostWriteNormalizer for Normalizer {
    fn normalize<'a>(
        &'a self,
        workdir: &'a Path,
        path: &'a Path,
    ) -> BoxFuture<'a, PostWriteOutcome> {
        Box::pin(async move {
            let cancel = crate::tool::tool_host::post_write_cancel().unwrap_or_default();
            let timeout = crate::tool::deadline::current().map_or(Duration::from_secs(30), |run| {
                run.remaining().min(Duration::from_secs(30))
            });
            let request = Packet::new(b::NormalizeRequest {
                handle: self.handle,
                reservation_token: scope_token(),
                workdir: workdir.as_os_str().as_bytes().to_vec(),
                path: path.as_os_str().as_bytes().to_vec(),
            });
            let peer = self.peer.clone();
            let guard = crate::tool::tool_host::CONTEXT
                .try_with(|metadata| (metadata.tasks.clone(), (metadata.reserve)(path)))
                .ok();
            let run = async move {
                let operation = CancellationToken::new();
                if cancel.is_cancelled() || timeout.is_zero() {
                    return Err(crate::tool::host_runtime::HostError::Cancelled);
                }
                let call = peer.call(post_write::NORMALIZE, request, None, Some(&operation));
                tokio::pin!(call);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        operation.cancel();
                        call.await
                    }
                    () = tokio::time::sleep(timeout) => {
                        operation.cancel();
                        call.await?;
                        Err(crate::tool::host_runtime::HostError::Cancelled)
                    }
                    result = &mut call => result,
                }
            };
            let response = match guard {
                Some((tasks, Some(reservation))) => tasks
                    .spawn(async move {
                        let _reservation = reservation;
                        run.await
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(crate::tool::host_runtime::HostError::Internal(
                            error.to_string(),
                        ))
                    }),
                Some((_, None)) => Err(crate::tool::host_runtime::HostError::PermissionDenied(
                    "post-write path is outside the live reservation".into(),
                )),
                None => run.await,
            };
            match response {
                Ok(reply) => PostWriteOutcome {
                    modified: reply.message.modified,
                    warnings: reply.message.warnings,
                },
                Err(error) => PostWriteOutcome {
                    modified: false,
                    warnings: vec![error.to_string()],
                },
            }
        })
    }
}
