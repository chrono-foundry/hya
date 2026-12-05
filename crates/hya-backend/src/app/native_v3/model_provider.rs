//! Mount negotiated provider descriptors on the host HTTP codec.

use crate::app::provider_kinds::NativeKind;
use std::sync::Arc;

use crate::bundle::Bundle;
use crate::provider::{
    CatalogFailure, CompletionRequest, Decoder as LegacyDecoder, DiscoveredModel, ModelCompat,
    ModelCost, Protocol, ProviderError, ProviderKindEntry, ReasoningEffort, ReasoningReplayPolicy,
    http::host_codec::{
        Authority, EncodeInput, Encoded, HostDecoder, HostEncoder, HostProtocol, Purpose, SseRead,
    },
};
use crate::tool_loader::{Attachment, Conduit, decode_v3_event, encode_v3_message};
use bytes::Bytes;
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Event, MessageId, SessionId};
use hya_native_v3_wire::{
    dispatch::provider::protocol,
    ffi::{
        BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, DELIVERY_LOSSLESS_ORDERED, MEDIA_JSON, MEDIA_OPAQUE,
        MEDIA_TEXT,
    },
    rpc::Packet,
    wire::{self as w, provider as p},
};

use super::{LazyLoaded, Peer, rpc_error, scope_token};

mod oauth;

pub(super) use oauth::Flows;

pub(super) fn registrations(
    bundle: &Bundle,
    loaded: &Arc<LazyLoaded>,
    oauth: &Arc<Flows>,
) -> anyhow::Result<Vec<NativeKind>> {
    use w::handshake::registration::Descriptor;
    let peer = Peer::new(loaded);
    let mut flows = std::collections::HashMap::new();
    for registration in &loaded.description.registrations {
        if let Some(Descriptor::Oauth(facts)) = &registration.descriptor {
            anyhow::ensure!(
                loaded.description.registrations.iter().any(|entry| {
                    entry.handle == facts.protocol_handle
                        && matches!(entry.descriptor, Some(Descriptor::Protocol(_)))
                }),
                "{} OAuth type {} targets an unknown protocol",
                bundle.identity().id,
                facts.oauth_type,
            );
            let flow = oauth::Flow::register(
                loaded.clone(),
                registration.handle,
                facts.clone(),
                oauth.clone(),
            )?;
            anyhow::ensure!(
                flows.insert(facts.protocol_handle, flow).is_none(),
                "{} registered multiple OAuth flows for one protocol",
                bundle.identity().id
            );
        }
    }
    let mut kinds = Vec::new();
    for registration in &loaded.description.registrations {
        let Some(Descriptor::Protocol(facts)) = &registration.descriptor else {
            continue;
        };
        anyhow::ensure!(
            !facts.kind.trim().is_empty()
                && facts.aliases.iter().all(|label| !label.trim().is_empty()),
            "{} has an empty provider kind or alias",
            bundle.identity().id
        );
        let codec = Arc::new(Codec {
            _generation: loaded.clone(),
            peer: peer.clone(),
            handle: registration.handle,
            facts: facts.clone(),
            replay: replay_policy(facts.reasoning_replay)?,
        });
        kinds.push(NativeKind {
            entry: ProviderKindEntry {
                protocol: Arc::new(Facts(codec.clone())),
                auth_flow: flows.remove(&registration.handle),
            },
            codec,
            aliases: facts.aliases.clone(),
        });
    }
    Ok(kinds)
}

pub(super) fn replay_policy(code: i32) -> anyhow::Result<ReasoningReplayPolicy> {
    use w::ReasoningReplay as R;
    Ok(match R::try_from(code)? {
        R::Unspecified | R::None => ReasoningReplayPolicy::None,
        R::ProviderData => ReasoningReplayPolicy::ProviderData,
        R::SignedCurrentTurn => ReasoningReplayPolicy::SignedCurrentTurn,
        R::ReasoningContent => ReasoningReplayPolicy::ReasoningContent,
        R::GoogleThought => ReasoningReplayPolicy::GoogleThought,
    })
}

fn wire_error(error: impl std::fmt::Display) -> ProviderError {
    ProviderError::Decode(error.to_string())
}

struct Codec {
    _generation: Arc<LazyLoaded>,
    peer: Peer,
    handle: u64,
    facts: p::ProtocolRegistration,
    replay: ReasoningReplayPolicy,
}

// Config and route facts still share the existing Protocol lookup. All
// request I/O uses the asynchronous host codec.
struct Facts(Arc<Codec>);

impl Protocol for Facts {
    fn kind(&self) -> &str {
        &self.0.facts.kind
    }
    fn description(&self) -> &str {
        &self.0.facts.description
    }
    fn min_output_tokens(&self) -> u32 {
        self.0.facts.min_output_tokens.max(1)
    }
    fn supports_prompt_cache(&self) -> bool {
        self.0.facts.prompt_cache
    }
    fn supports_tool_images(&self) -> bool {
        self.0.facts.tool_images
    }
    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        self.0.replay
    }
    fn models_url(&self, _: &str) -> Result<String, CatalogFailure> {
        Err(CatalogFailure::Schema)
    }
    fn encode(&self, _: &CompletionRequest) -> Result<serde_json::Value, ProviderError> {
        Err(wire_error("native v3 provider requires the host codec"))
    }
    fn decoder(
        &self,
        _: SessionId,
        _: MessageId,
        _: Option<ReasoningEffort>,
    ) -> Box<dyn LegacyDecoder> {
        Box::new(FactsOnlyDecoder)
    }
}

struct FactsOnlyDecoder;
impl LegacyDecoder for FactsOnlyDecoder {
    fn push(&mut self, _: &str) -> Result<Vec<Event>, ProviderError> {
        Err(wire_error("native v3 provider requires the host decoder"))
    }
    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        Err(wire_error("native v3 provider requires the host decoder"))
    }
}

fn authority(input: Authority<'_>) -> p::RequestAuthority {
    let purpose = match input.purpose {
        Purpose::Completion => p::RequestPurpose::Completion,
        Purpose::Compaction => p::RequestPurpose::Compaction,
        Purpose::Catalog => p::RequestPurpose::Catalog,
    };
    p::RequestAuthority {
        token: scope_token(),
        purpose: purpose as i32,
        bearer_token: input.has_bearer.then(scope_token),
        account_id: input.account_id.map(str::to_owned),
        gateway_partition: input.gateway_partition,
    }
}

fn wire_input(
    handle: u64,
    input: &EncodeInput<'_>,
    authority: p::RequestAuthority,
) -> p::EncodeInput {
    p::EncodeInput {
        handle,
        model: input.model.to_string(),
        base_url: input.base_url.into(),
        authority: Some(authority),
        output_limit: input.output_limit,
        max_output_tokens: input.max_output_tokens,
        temperature: input.temperature,
        reasoning_effort: input.reasoning.map(|effort| effort.as_str().to_owned()),
        images: input.images,
        prompt_cache: input.prompt_cache,
        session: input.session.map(|session| session.to_string()),
        ..Default::default()
    }
}

fn attach_serde<M>(
    packet: &mut Packet<M, Attachment>,
    body: &impl serde::Serialize,
) -> Result<w::AttachmentRef, ProviderError> {
    attach_bytes(packet, MEDIA_JSON, serde_json::to_vec(body)?)
}

fn attach_bytes<M>(
    packet: &mut Packet<M, Attachment>,
    media: u32,
    data: Vec<u8>,
) -> Result<w::AttachmentRef, ProviderError> {
    packet
        .attach(Attachment::Bytes { media, data })
        .map_err(wire_error)
}

fn text<M>(
    packet: &mut Packet<M, Attachment>,
    value: Option<&str>,
) -> Result<(Option<String>, Option<w::AttachmentRef>), ProviderError> {
    match value {
        Some(value) if value.len() > 4096 => Ok((
            None,
            Some(attach_bytes(packet, MEDIA_TEXT, value.as_bytes().to_vec())?),
        )),
        value => Ok((value.map(str::to_owned), None)),
    }
}

fn encoded<M>(
    reply: Packet<M, Attachment>,
    request: Option<p::EncodedRequest>,
    bearer: Option<u64>,
    previous: &[Bytes],
) -> Result<Encoded, ProviderError> {
    use p::body_slice::Source;
    let request = request.ok_or_else(|| wire_error("native codec omitted the encoded request"))?;
    let mut data = reply
        .attachments
        .into_iter()
        .map(|attachment| match attachment {
            Attachment::Bytes { media, data } => (media, Bytes::from(data)),
            Attachment::Slab(slab) => (slab.media(), Bytes::from_owner(slab)),
        })
        .collect::<Vec<_>>();
    let mut body = |reference: w::AttachmentRef| {
        let (media, bytes) = data
            .get_mut(reference.index as usize)
            .ok_or_else(|| wire_error("unknown encoded body attachment"))?;
        if *media != MEDIA_JSON {
            return Err(wire_error("encoded body must use JSON media"));
        }
        Ok::<_, ProviderError>(bytes.clone())
    };
    let slices = match (request.json_body, request.body_slices.is_empty()) {
        (Some(reference), true) => vec![body(reference)?],
        (Some(_), false) => return Err(wire_error("multiple encoded body representations")),
        (None, _) => request
            .body_slices
            .into_iter()
            .map(|slice| match slice.source {
                Some(Source::Bytes(reference)) => body(reference),
                Some(Source::PreviousIndex(index)) => previous
                    .get(index as usize)
                    .cloned()
                    .ok_or_else(|| wire_error("unknown previous body slice")),
                None => Err(wire_error("missing body slice source")),
            })
            .collect::<Result<_, _>>()?,
    };
    let bindings = request
        .auth_headers
        .into_iter()
        .map(|header| {
            if Some(header.auth_token) != bearer {
                return Err(wire_error("codec returned an out-of-scope auth token"));
            }
            Ok((header.name, header.prefix))
        })
        .collect::<Result<_, _>>()?;
    Ok(Encoded {
        url: request.url,
        slices,
        headers: request
            .headers
            .into_iter()
            .map(|header| (header.name, header.value))
            .collect(),
        bindings,
    })
}

#[derive(Default)]
struct EncoderCache {
    handle: u64,
    route: Option<(String, ModelCompat, bool)>,
    system: Option<String>,
    tools: Option<u64>,
    messages: usize,
    body: Vec<Bytes>,
}

struct Encoder {
    _generation: Arc<LazyLoaded>,
    peer: Peer,
    protocol: u64,
    cache: EncoderCache,
}

impl Encoder {
    fn release(&mut self) {
        if self.cache.handle != 0 {
            let _ = self.peer.start_if_loaded(
                protocol::RELEASE_ENCODER,
                Packet::new(p::ReleaseEncoderRequest {
                    encoder: self.cache.handle,
                }),
                None,
                0,
            );
            self.cache = EncoderCache::default();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.release();
    }
}

impl HostEncoder for Encoder {
    fn encode<'a>(
        &'a mut self,
        input: EncodeInput<'a>,
    ) -> BoxFuture<'a, Result<Encoded, ProviderError>> {
        Box::pin(async move {
            let route = (input.model.to_string(), input.compat.clone(), input.images);
            if self.cache.route.as_ref() != Some(&route) {
                self.release();
            }
            let authority = authority(input.authority);
            let bearer = authority.bearer_token;
            let mut packet = Packet::new(p::EncodeRequest {
                input: Some(wire_input(self.protocol, &input, authority)),
                encoder: (self.cache.handle != 0).then_some(self.cache.handle),
                ..Default::default()
            });
            let compat = attach_serde(&mut packet, input.compat)?;
            if let Some(wire) = packet.message.input.as_mut() {
                wire.compatibility = Some(compat);
            }

            if self.cache.handle == 0 || self.cache.system.as_deref() != input.system {
                let (instructions, body) = text(&mut packet, input.system)?;
                packet.message.segments.push(p::EncodeSegment {
                    kind: p::SegmentKind::System as i32,
                    revision: 0,
                    content: Some(p::encode_segment::Content::System(p::SystemSegment {
                        instructions,
                        body,
                    })),
                });
            }
            if self.cache.handle == 0
                || input.tool_revision.is_none()
                || self.cache.tools != input.tool_revision
            {
                let mut tools = Vec::with_capacity(input.tools.len());
                for tool in input.tools {
                    tools.push(w::ToolSchema {
                        name: tool.name.to_string(),
                        description: tool.description.clone(),
                        input_schema: Some(attach_serde(&mut packet, &tool.input_schema)?),
                        output_schema: tool
                            .output_schema
                            .as_ref()
                            .map(|schema| attach_serde(&mut packet, schema))
                            .transpose()?,
                    });
                }
                packet.message.segments.push(p::EncodeSegment {
                    kind: p::SegmentKind::Tools as i32,
                    revision: 0,
                    content: Some(p::encode_segment::Content::Tools(p::ToolsSegment { tools })),
                });
            }
            let unchanged = input
                .unchanged_messages
                .min(self.cache.messages)
                .min(input.messages.len());
            if unchanged < self.cache.messages {
                packet.message.invalidate.push(p::SegmentInvalidation {
                    kind: p::SegmentKind::History as i32,
                    from_revision: unchanged as u64,
                });
            }
            for (offset, message) in input.messages[unchanged..].iter().enumerate() {
                let message = encode_v3_message(&mut packet, message).map_err(wire_error)?;
                packet.message.segments.push(p::EncodeSegment {
                    kind: p::SegmentKind::History as i32,
                    revision: (unchanged + offset) as u64,
                    content: Some(p::encode_segment::Content::Messages(p::MessageSegment {
                        messages: vec![message],
                    })),
                });
            }
            let result = self
                .peer
                .call(protocol::ENCODE, packet, input.session, None)
                .await;
            let mut reply = match result {
                Ok(reply) => reply,
                Err(error) => {
                    self.release();
                    return Err(wire_error(error));
                }
            };
            if reply.message.encoder == 0
                || (self.cache.handle != 0 && self.cache.handle != reply.message.encoder)
            {
                self.release();
                return Err(wire_error(
                    "native codec returned an invalid encoder handle",
                ));
            }
            self.cache.handle = reply.message.encoder;
            let request = reply.message.request.take();
            let encoded = match encoded(reply, request, bearer, &self.cache.body) {
                Ok(encoded) => encoded,
                Err(error) => {
                    self.release();
                    return Err(error);
                }
            };
            self.cache.route = Some(route);
            if self.cache.system.as_deref() != input.system {
                self.cache.system = input.system.map(str::to_owned);
            }
            self.cache.tools = input.tool_revision;
            self.cache.messages = input.messages.len();
            self.cache.body.clone_from(&encoded.slices);
            Ok(encoded)
        })
    }
}

impl HostProtocol for Codec {
    fn encoder(&self) -> Box<dyn HostEncoder> {
        Box::new(Encoder {
            _generation: self._generation.clone(),
            peer: self.peer.clone(),
            protocol: self.handle,
            cache: EncoderCache::default(),
        })
    }

    fn reasoning_variant_labels(&self) -> &[String] {
        &self.facts.reasoning_variant_labels
    }

    fn decoder<'a>(
        &'a self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> BoxFuture<'a, Result<Box<dyn HostDecoder>, ProviderError>> {
        Box::pin(async move {
            let reply = self
                .peer
                .call(
                    protocol::OPEN_DECODER,
                    Packet::new(p::OpenDecoderRequest {
                        handle: self.handle,
                        session: session.to_string(),
                        message_id: message.to_string(),
                        reasoning_effort: reasoning.map(|effort| effort.as_str().into()),
                    }),
                    Some(session),
                    None,
                )
                .await
                .map_err(wire_error)?;
            let handle = reply.message.decoder;
            if handle == 0 {
                return Err(wire_error("native codec returned a zero decoder handle"));
            }
            let (client, encoding) = self.peer.resolve().await.map_err(wire_error)?;
            let mut decoder = Decoder {
                _generation: self._generation.clone(),
                peer: self.peer.clone(),
                client: client.clone(),
                encoding,
                session,
                message,
                handle,
                conduit: None,
                pending: None,
                runtime: tokio::runtime::Handle::current(),
            };
            let conduit = client
                .take_conduit(reply.message.durable_conduit)
                .map_err(|code| wire_error(rpc_error(code.into())))?;
            let config = conduit.config();
            if config.direction != BUNDLE_TO_HOST
                || config.delivery_class != DELIVERY_LOSSLESS_ORDERED
            {
                return Err(wire_error(
                    "decoder requires a lossless bundle-to-host conduit",
                ));
            }
            decoder.conduit = Some(conduit);
            Ok(Box::new(decoder) as Box<dyn HostDecoder>)
        })
    }

    fn compact_request<'a>(
        &'a self,
        input: EncodeInput<'a>,
    ) -> BoxFuture<'a, Result<Option<Encoded>, ProviderError>> {
        Box::pin(async move {
            if !self.facts.compact {
                return Ok(None);
            }
            let authority = authority(input.authority);
            let bearer = authority.bearer_token;
            let mut packet = Packet::new(p::CompactEncodeRequest {
                input: Some(wire_input(self.handle, &input, authority)),
                ..Default::default()
            });
            (packet.message.system, packet.message.system_body) = text(&mut packet, input.system)?;
            for message in input.messages {
                let message = encode_v3_message(&mut packet, message).map_err(wire_error)?;
                packet.message.messages.push(message);
            }
            let mut reply = self
                .peer
                .call(protocol::COMPACT_REQUEST, packet, input.session, None)
                .await
                .map_err(wire_error)?;
            let request = reply.message.request.take();
            encoded(reply, request, bearer, &[]).map(Some)
        })
    }

    fn compact_reply<'a>(
        &'a self,
        body: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<serde_json::Value>, ProviderError>> {
        Box::pin(async move {
            let mut packet = Packet::new(p::CompactReplyRequest {
                handle: self.handle,
                payload: None,
            });
            packet.message.payload = Some(attach_bytes(&mut packet, MEDIA_JSON, body)?);
            let reply = self
                .peer
                .call(protocol::COMPACT_REPLY, packet, None, None)
                .await
                .map_err(wire_error)?;
            match super::decode_json(&reply, reply.message.marker.as_ref()).map_err(wire_error)? {
                Some(serde_json::Value::Array(items)) => Ok(items),
                _ => Err(wire_error(
                    "compaction marker must carry self-contained input items",
                )),
            }
        })
    }

    fn catalog_request<'a>(
        &'a self,
        base_url: &'a str,
        endpoint: Option<&'a str>,
        cursor: Option<&'a str>,
        input: Authority<'a>,
    ) -> BoxFuture<'a, Result<Encoded, ProviderError>> {
        Box::pin(async move {
            let authority = authority(input);
            let bearer = authority.bearer_token;
            let mut reply = self
                .peer
                .call(
                    protocol::CATALOG_REQUEST,
                    Packet::new(p::CatalogPageRequest {
                        handle: self.handle,
                        base_url: base_url.into(),
                        endpoint: endpoint.map(str::to_owned),
                        cursor: cursor.map(str::to_owned),
                        authority: Some(authority),
                    }),
                    None,
                    None,
                )
                .await
                .map_err(wire_error)?;
            let request = reply.message.request.take();
            encoded(reply, request, bearer, &[])
        })
    }

    fn catalog_parse<'a>(
        &'a self,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<(Vec<DiscoveredModel>, Option<String>), ProviderError>> {
        Box::pin(async move {
            let mut packet = Packet::new(p::CatalogParseRequest {
                handle: self.handle,
                payload: None,
            });
            packet.message.payload = Some(attach_bytes(&mut packet, MEDIA_JSON, payload)?);
            let reply = self
                .peer
                .call(protocol::CATALOG_PARSE, packet, None, None)
                .await
                .map_err(wire_error)?;
            let models = reply
                .message
                .models
                .into_iter()
                .map(|row| {
                    let caps = row.capabilities.unwrap_or_default();
                    DiscoveredModel {
                        id: row.model,
                        reasoning_default: row.reasoning_default,
                        reasoning_variants: row.reasoning_variants,
                        display_name: row.display_name,
                        context_limit: (caps.max_context != 0).then_some(caps.max_context),
                        output_limit: (caps.max_output != 0).then_some(caps.max_output),
                        tools: row.tools,
                        image_input: caps.image_input,
                        cost: caps.cost.map(|cost| ModelCost {
                            input: cost.input,
                            output: cost.output,
                            cache_read: cost.cache_read,
                            cache_write: cost.cache_write,
                        }),
                    }
                })
                .collect();
            Ok((models, reply.message.next_cursor))
        })
    }
}

struct Decoder {
    _generation: Arc<LazyLoaded>,
    peer: Peer,
    client: crate::tool_loader::V3Client,
    encoding: u32,
    session: SessionId,
    message: MessageId,
    handle: u64,
    conduit: Option<Conduit>,
    pending: Option<crate::tool_loader::Call>,
    runtime: tokio::runtime::Handle,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(call) = self.pending.take() {
            self.client.cancel(call.id());
            drop(self.conduit.take());
            let peer = self.peer.clone();
            let generation = self._generation.clone();
            let handle = self.handle;
            let session = self.session;
            self.runtime.spawn(async move {
                let _generation = generation;
                call.wait().await;
                release_decoder(&peer, handle, session);
            });
        } else {
            release_decoder(&self.peer, self.handle, self.session);
        }
    }
}

fn release_decoder(peer: &Peer, handle: u64, session: SessionId) {
    let _ = peer.start_if_loaded(
        protocol::RELEASE_DECODER,
        Packet::new(p::ReleaseDecoderRequest { decoder: handle }),
        Some(session),
        0,
    );
}

impl HostDecoder for Decoder {
    fn read<'a>(
        &'a mut self,
        read: SseRead,
        eof: bool,
        events: &'a mut Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let conduit = self
                .conduit
                .as_ref()
                .ok_or_else(|| wire_error("decoder conduit is closed"))?;
            let mut packet = Packet::new(p::DecodeReadRequest {
                decoder: self.handle,
                eof,
                durable_conduit: conduit.id(),
                ..Default::default()
            });
            if !read.frames.is_empty() {
                let mut offsets = Vec::with_capacity(read.frames.len() * size_of::<u32>());
                for frame in read.frames {
                    let end = u32::try_from(frame.end).map_err(wire_error)?;
                    offsets.extend_from_slice(&end.to_le_bytes());
                }
                packet.message.data = Some(attach_bytes(&mut packet, MEDIA_TEXT, read.data)?);
                packet.message.frame_offsets =
                    Some(attach_bytes(&mut packet, MEDIA_OPAQUE, offsets)?);
            }
            let (running, _, _) = self
                .peer
                .start_async(protocol::DECODE_READ, packet, Some(self.session), 0)
                .await
                .map_err(wire_error)?;
            let running = self.pending.insert(running);
            let output = DecodedRead {
                encoding: self.encoding,
                session: self.session,
                message: self.message,
            };
            let mut consumed = 0;
            let previous_events = events.len() as u64;
            loop {
                tokio::select! {
                    biased;
                    reply = running.wait_ref() => {
                        self.pending = None;
                        output.drain(conduit, events, &mut consumed)?;
                        let expected = Peer::decode_reply_with::<p::DecodeReadResponse>(self.encoding, reply)
                            .map_err(wire_error)?.message.records_emitted;
                        if expected != events.len() as u64 - previous_events {
                            return Err(wire_error("decoder reported a mismatched record count"));
                        }
                        return Ok(());
                    }
                    readable = conduit.wait_readable(0) => {
                        readable.map_err(|code| wire_error(rpc_error(code.into())))?;
                        output.drain(conduit, events, &mut consumed)?;
                    }
                }
            }
        })
    }
}

struct DecodedRead {
    encoding: u32,
    session: SessionId,
    message: MessageId,
}

impl DecodedRead {
    fn drain(
        &self,
        conduit: &Conduit,
        events: &mut Vec<Event>,
        consumed: &mut usize,
    ) -> Result<(), ProviderError> {
        loop {
            let records = conduit
                .drain_batch(0, 256)
                .map_err(|code| wire_error(rpc_error(code.into())))?;
            if records.is_empty() {
                return Ok(());
            }
            for item in records {
                let slab = item
                    .payload
                    .filter(|_| item.header.kind == CONDUIT_RECORD_DATA)
                    .ok_or_else(|| wire_error("invalid durable decoder record"))?;
                *consumed += slab.bytes().len();
                if *consumed > 4 * 1024 * 1024 {
                    return Err(wire_error("decoded events exceed the per-read byte limit"));
                }
                let mut record: p::DecodeRecord =
                    hya_native_v3_wire::rpc::decode_message(slab.bytes(), self.encoding)
                        .map_err(wire_error)?;
                let envelope = record
                    .event
                    .take()
                    .and_then(|event| event.envelope)
                    .filter(|item| {
                        item.session
                            .parse::<SessionId>()
                            .is_ok_and(|session| session == self.session)
                    })
                    .ok_or_else(|| wire_error("decoder event was outside the bound session"))?;
                let event = envelope
                    .event
                    .ok_or_else(|| wire_error("missing decoded event"))?;
                let packet = Packet {
                    message: (),
                    attachments: record
                        .attachments
                        .into_iter()
                        .map(|body| Attachment::Bytes {
                            media: body.media,
                            data: body.data,
                        })
                        .collect(),
                };
                let event = decode_v3_event(&packet, self.session, event).map_err(wire_error)?;
                let message = match &event {
                    Event::TextStart { message, .. }
                    | Event::TextDelta { message, .. }
                    | Event::TextReplace { message, .. }
                    | Event::TextEnd { message, .. }
                    | Event::ReasoningStart { message, .. }
                    | Event::ReasoningDelta { message, .. }
                    | Event::ReasoningReplace { message, .. }
                    | Event::ReasoningEnd { message, .. }
                    | Event::ToolInputStart { message, .. }
                    | Event::ToolInputDelta { message, .. }
                    | Event::ToolCallRequested { message, .. }
                    | Event::MessageFinished { message, .. } => Some(*message),
                    Event::UsageRecorded { message, .. } => *message,
                    _ => None,
                };
                if message != Some(self.message) {
                    return Err(wire_error(
                        "decoder emitted an event outside the bound model message",
                    ));
                }
                events.push(event);
            }
        }
    }
}

#[cfg(test)]
mod tests;
