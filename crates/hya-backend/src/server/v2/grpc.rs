//! The gRPC binding for `hya.v2`: one tower service for every rpc.
//!
//! A unary rpc listed in the generated table (`grpc_generated.rs`, from
//! the same `// hya.http:` mappings as the HTTP routes) is answered by its
//! HTTP route: the protobuf request is re-encoded as protojson, dispatched
//! in process through the router, and the JSON answer is encoded back. The
//! streaming rpcs, the bundle API passthrough, and `WaitTurn` are served
//! from the operations HTTP shares.

// tonic fixes `Status` as the error type of every rpc.
#![allow(clippy::result_large_err)]

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::http::{self, HeaderValue};
use futures::{FutureExt as _, Stream, StreamExt};
use hya_api::v2 as pb;
use prost::Message;
use prost::bytes::{Buf as _, BufMut as _};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder, ProstCodec};
use tonic::server::Grpc;
use tonic::{Request as GrpcRequest, Response as GrpcResponse, Status};

use super::events::{self, StreamScope};
use crate::server::{AppState, Origin};

/// The `hya.v2` gRPC services over one application state: what
/// [`crate::server::Server`] routes `application/grpc*` requests to (behind
/// [`crate::server::GrpcHostLayer`]). Cheap to clone.
#[derive(Clone)]
pub struct V2Grpc(Arc<Binding>);

struct Binding {
    state: crate::server::ServerState,
    hosts: crate::server::HostPolicy,
    router: axum::Router,
}

/// A request message as protojson fields.
type Fields = Map<String, Value>;

/// One unary rpc answered by its HTTP route.
struct Route {
    /// `/hya.v2.<Service>/<Method>`.
    grpc: &'static str,
    method: &'static str,
    /// The HTTP path; a `{field}` segment names a protojson request field.
    path: &'static str,
    /// Decode the protobuf request into its protojson fields.
    request: fn(&[u8]) -> Result<Fields, Status>,
    /// Encode the protojson answer as the protobuf response.
    response: fn(&[u8]) -> Result<Bytes, Status>,
}

macro_rules! routes {
    ($($grpc:literal $method:ident $path:literal $request:ident $response:ident;)*) => {
        const ROUTES: &[Route] = &[$(Route {
            grpc: $grpc,
            method: stringify!($method),
            path: $path,
            request: request_fields::<pb::$request>,
            response: response_message::<pb::$response>,
        },)*];
    };
}

include!("grpc_generated.rs");

impl V2Grpc {
    /// Build the binding over the application state's one server state
    /// and its `/v2` router: a router, binding, or [`crate::server::Server`] made
    /// from the same `AppState` (or a clone) shares it.
    #[must_use]
    pub fn new(app: AppState) -> Self {
        Self(Arc::new(Binding {
            hosts: (*app.hosts).clone(),
            state: app.server_state(),
            router: crate::server::router(app),
        }))
    }
}

impl<B> tower::Service<http::Request<B>> for V2Grpc
where
    B: axum::body::HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError> + Send,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        Box::pin(self.0.clone().serve(request).map(Ok))
    }
}

/// Wrap a `Binding` handler as the tower service tonic's [`Grpc`] calls.
fn rpc<Req, Resp, F, Fut>(
    binding: &Arc<Binding>,
    handler: F,
) -> impl tower::Service<GrpcRequest<Req>, Response = GrpcResponse<Resp>, Error = Status, Future = Fut>
where
    F: Fn(Arc<Binding>, GrpcRequest<Req>) -> Fut,
    Fut: Future<Output = Result<GrpcResponse<Resp>, Status>>,
{
    let binding = binding.clone();
    tower::service_fn(move |request| handler(binding.clone(), request))
}

impl Binding {
    async fn serve<B>(
        self: Arc<Self>,
        request: http::Request<B>,
    ) -> http::Response<tonic::body::Body>
    where
        B: axum::body::HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Into<axum::BoxError> + Send,
    {
        let path = request.uri().path();
        // The Turn service accepts prompts with attachments.
        let limit = path
            .starts_with("/hya.v2.Turn/")
            .then_some(crate::server::MAX_TURN_GRPC_MESSAGE_BYTES);
        fn grpc<C: Codec>(codec: C, limit: Option<usize>) -> Grpc<C> {
            Grpc::new(codec).apply_max_message_size_config(limit, None)
        }
        match path {
            "/hya.v2.Events/StreamSessionEvents" => {
                grpc(RawCodec, limit)
                    .server_streaming(rpc(&self, Self::stream_session_events), request)
                    .await
            }
            "/hya.v2.Events/StreamGlobalEvents" => {
                grpc(RawCodec, limit)
                    .server_streaming(rpc(&self, Self::stream_global_events), request)
                    .await
            }
            "/hya.v2.Mcp/OpenMcpSession" => {
                grpc(ProstCodec::default(), limit)
                    .server_streaming(rpc(&self, Self::open_mcp_session), request)
                    .await
            }
            "/hya.v2.Pty/StreamPty" => {
                grpc(ProstCodec::default(), limit)
                    .streaming(rpc(&self, Self::stream_pty), request)
                    .await
            }
            "/hya.v2.BundleApi/InvokeSessionBundleApi" => {
                grpc(ProstCodec::default(), limit)
                    .unary(rpc(&self, Self::invoke_session_bundle_api), request)
                    .await
            }
            "/hya.v2.BundleApi/InvokeGlobalBundleApi" => {
                grpc(ProstCodec::default(), limit)
                    .unary(rpc(&self, Self::invoke_global_bundle_api), request)
                    .await
            }
            "/hya.v2.Turn/WaitTurn" => {
                grpc(ProstCodec::default(), limit)
                    .unary(rpc(&self, Self::wait_turn), request)
                    .await
            }
            path => match ROUTES.iter().find(|route| route.grpc == path) {
                Some(route) => {
                    grpc(RawCodec, limit)
                        .unary(
                            rpc(&self, move |binding, request| binding.unary(route, request)),
                            request,
                        )
                        .await
                }
                None => Status::unimplemented("").into_http(),
            },
        }
    }

    /// Answer a table rpc through its HTTP route.
    async fn unary(
        self: Arc<Self>,
        route: &'static Route,
        request: GrpcRequest<Bytes>,
    ) -> Result<GrpcResponse<Bytes>, Status> {
        let (ctx, message) = split(request);
        if route.grpc.starts_with("/hya.v2.RelayControl/") {
            require_loopback_peer(&ctx)?;
        }
        let fields = (route.request)(&message)?;
        let answer = self.dispatch(&ctx, route, fields).await?;
        (route.response)(&answer).map(GrpcResponse::new)
    }

    /// Call the `/v2` router in process with the request `fields` as
    /// protojson, carrying the gRPC call's context (`ctx`): its origin (a
    /// relay-origin call stays one, so the relay refusals hold), its peer
    /// address, and its admitted host and browser headers.
    async fn dispatch(&self, ctx: &Call, route: &Route, fields: Fields) -> Result<Bytes, Status> {
        let mut path_fields = Vec::new();
        let segments = route.path.split('/').map(|segment| {
            match segment
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
            {
                Some(name) => {
                    path_fields.push(name);
                    encode(&field(&fields, name))
                }
                None => segment.to_owned(),
            }
        });
        let mut uri = segments.collect::<Vec<_>>().join("/");
        if matches!(route.method, "GET" | "DELETE") {
            let query = query_of(&fields);
            let query = query
                .iter()
                .filter(|(key, _)| !path_fields.contains(&key.as_str()));
            for (index, (key, value)) in query.enumerate() {
                uri.push(if index == 0 { '?' } else { '&' });
                uri.push_str(&format!("{}={}", encode(key), encode(value)));
            }
        }
        let body = serde_json::to_vec(&fields).map_err(|error| {
            super::V2Error::grpc_status_from_code(
                hya_api::error::Code::InvalidArgument,
                format!("invalid request fields: {error}"),
            )
        })?;
        let mut http_request = http::Request::builder()
            .method(route.method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("content-length", HeaderValue::from(body.len()))
            .body(Body::from(body))
            .map_err(|error| Status::internal(format!("build request: {error}")))?;
        ctx.apply(&mut http_request);
        use tower::ServiceExt as _;
        let Ok(response) = self.router.clone().oneshot(http_request).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024)
            .await
            .map_err(|error| Status::internal(format!("read body: {error}")))?;
        if !status.is_success() {
            return Err(status_from_error_body(&bytes));
        }
        Ok(bytes)
    }

    /// Enforce the same host allowlist, relay browser refusal, and removed
    /// `x-hya-directory` header guard that the router runs on HTTP and on
    /// the table rpcs' dispatch.
    fn admit_call(&self, ctx: &Call) -> Result<(), Status> {
        let mut extensions = http::Extensions::new();
        if ctx.relay {
            extensions.insert(Origin::Relay);
        }
        if let Some(peer) = ctx.peer {
            extensions.insert(axum::extract::ConnectInfo(peer));
        }
        let uri = http::Uri::from_static("/v2/bundle-api");
        crate::server::host::admit(&self.hosts, &ctx.headers, &uri, &extensions)
            .map_err(|error| error.grpc_status())?;
        super::removed_directory_header(&ctx.headers).map_err(|error| error.grpc_status())
    }

    async fn wait_turn(
        self: Arc<Self>,
        request: GrpcRequest<pb::WaitTurnRequest>,
    ) -> Result<GrpcResponse<pb::TurnInfo>, Status> {
        let (ctx, inner) = split(request);
        self.admit_call(&ctx)?;
        super::turn::wait_turn_info(&self.state, inner)
            .await
            .map(GrpcResponse::new)
            .map_err(|error| error.grpc_status())
    }

    async fn invoke_session_bundle_api(
        self: Arc<Self>,
        request: GrpcRequest<pb::InvokeSessionBundleApiRequest>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        let (ctx, inner) = split(request);
        self.admit_call(&ctx)?;
        self.invoke_bundle_api(bundle_api_call(
            inner.bundle,
            Some(&inner.session),
            &inner.method,
            inner.path,
            inner.query,
            inner.body,
            inner.body_json,
        ))
        .await
    }

    async fn invoke_global_bundle_api(
        self: Arc<Self>,
        request: GrpcRequest<pb::InvokeGlobalBundleApiRequest>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        let (ctx, inner) = split(request);
        self.admit_call(&ctx)?;
        self.invoke_bundle_api(bundle_api_call(
            inner.bundle,
            None,
            &inner.method,
            inner.path,
            inner.query,
            inner.body,
            inner.body_json,
        ))
        .await
    }

    /// Serve one bundle API call through the same engine path the HTTP
    /// routes use. The HTTP handler answers the process's status and body
    /// verbatim (no envelope), so this binding calls the shared
    /// [`super::bundle_api::invoke`] directly instead of decoding an HTTP
    /// response: a process status (2xx or not) is an OK gRPC reply carrying
    /// `status`, and only host-side failures become a gRPC error.
    async fn invoke_bundle_api(
        &self,
        call: Result<crate::engine::BundleApiCall, super::V2Error>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        let call = call.map_err(|error| error.grpc_status())?;
        let bundle = call.bundle.clone();
        let outcome = super::bundle_api::invoke(&self.state, call)
            .await
            .map_err(|error| super::V2Error::from(error).grpc_status())?;
        let (content_type, body, body_json) = if outcome.body.is_null() {
            (String::new(), None, None)
        } else {
            let exact = serde_json::to_vec(&outcome.body).map_err(|error| {
                super::V2Error::internal(format!("encode body: {error}")).grpc_status()
            })?;
            (
                super::bundle_api::BUNDLE_API_CONTENT_TYPE.to_string(),
                Some(super::convert::to_pb_value(outcome.body)),
                Some(exact),
            )
        };
        Ok(GrpcResponse::new(pb::BundleApiResponse {
            bundle,
            api: outcome.api,
            status: u32::from(outcome.status),
            content_type,
            body,
            body_json,
        }))
    }

    async fn open_mcp_session(
        self: Arc<Self>,
        request: GrpcRequest<pb::OpenMcpSessionRequest>,
    ) -> Result<GrpcResponse<BoxStream<pb::OpenMcpSessionResponse>>, Status> {
        let (ctx, request) = split(request);
        require_loopback_peer(&ctx)?;
        if ctx.headers.contains_key("origin") || ctx.headers.contains_key("sec-fetch-site") {
            return Err(Status::permission_denied(
                "local editor connection required",
            ));
        }
        let stream = super::mcp_session::open(self.state.clone(), request)
            .await
            .map_err(|error| Status::new(error.code.grpc_code(), error.message))?;
        Ok(GrpcResponse::new(Box::pin(stream.map(Ok))))
    }

    /// Live frames carry their shared protobuf encoding, made at most once
    /// whatever the number of gRPC subscribers.
    fn live_frames(
        &self,
        scope: StreamScope,
        since_seq: u64,
        watching: Option<crate::server::ephemeral::WatchGuard>,
    ) -> GrpcResponse<BoxStream<Bytes>> {
        let frames = events::frame_stream(self.state.clone(), scope, since_seq, watching);
        GrpcResponse::new(Box::pin(
            frames.map(|frame| Ok(frame.protobuf_bytes().clone())),
        ))
    }

    async fn stream_session_events(
        self: Arc<Self>,
        request: GrpcRequest<Bytes>,
    ) -> Result<GrpcResponse<BoxStream<Bytes>>, Status> {
        let inner = decode::<pb::StreamSessionEventsRequest>(request.get_ref())?;
        let session = inner
            .session
            .parse::<hya_native_v3_wire::domain::SessionId>()
            .map_err(|_| Status::invalid_argument("invalid session id"))?;
        let watching = self
            .state
            .watchers
            .try_watch(session)
            .ok_or_else(|| Status::not_found(format!("session not found: {session}")))?;
        match self.state.engine.session_exists(session).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(Status::not_found(format!("session not found: {session}")));
            }
            Err(error) => return Err(Status::internal(error.to_string())),
        }
        Ok(self.live_frames(
            StreamScope::session(session, inner.include_descendants),
            inner.since_seq,
            Some(watching),
        ))
    }

    async fn stream_global_events(
        self: Arc<Self>,
        request: GrpcRequest<Bytes>,
    ) -> Result<GrpcResponse<BoxStream<Bytes>>, Status> {
        let inner = decode::<pb::StreamGlobalEventsRequest>(request.get_ref())?;
        Ok(self.live_frames(
            StreamScope::Global {
                interactions_only: inner.interactions_only,
            },
            inner.since_seq,
            None,
        ))
    }

    async fn stream_pty(
        self: Arc<Self>,
        request: GrpcRequest<tonic::Streaming<pb::PtyClientFrame>>,
    ) -> Result<GrpcResponse<BoxStream<pb::PtyServerFrame>>, Status> {
        use crate::server::support::pty_state::PtyEvent;
        use hya_api::v2::pty_client_frame::Frame as F;
        let mut client = request.into_inner();
        // The first client frame must attach to a PTY session.
        let attach = match client.next().await {
            Some(Ok(frame)) => match frame.frame {
                Some(F::Attach(attach)) => attach,
                _ => return Err(Status::invalid_argument("first frame must attach")),
            },
            _ => return Err(Status::cancelled("stream closed before attach")),
        };
        let id = attach.id;
        let Some(mut attachment) = self.state.pty.attach(&id, None).await else {
            return Err(Status::not_found(format!("pty session not found: {id}")));
        };
        let state = self.state.clone();
        let (output_tx, output_rx) =
            tokio::sync::mpsc::channel::<Result<pb::PtyServerFrame, Status>>(64);
        let output = |frame| pb::PtyServerFrame { frame: Some(frame) };
        tokio::spawn(async move {
            use pb::pty_server_frame::Frame as Out;
            if !attachment.replay.is_empty()
                && output_tx
                    .send(Ok(output(Out::Output(
                        attachment.replay.clone().into_bytes(),
                    ))))
                    .await
                    .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    frame = client.next() => {
                        let Some(Ok(frame)) = frame else { break };
                        match frame.frame {
                            Some(F::Input(bytes)) => {
                                let _ = state.pty.write(&id, &String::from_utf8_lossy(&bytes)).await;
                            }
                            Some(F::Upload(upload)) => {
                                let reply = output(super::pty::upload_refused(upload.id));
                                if output_tx.send(Ok(reply)).await.is_err() {
                                    break;
                                }
                            }
                            Some(F::Attach(_)) | Some(F::Resize(_)) | Some(F::Ping(_)) | None => {}
                        }
                    }
                    event = attachment.events.recv() => match event {
                        Ok(PtyEvent::Data(chunk)) => {
                            let frame = output(Out::Output(chunk.into_bytes()));
                            if output_tx.send(Ok(frame)).await.is_err() {
                                break;
                            }
                        }
                        Ok(PtyEvent::End) => {
                            let _ = output_tx.send(Ok(output(Out::Exit(0)))).await;
                            break;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    },
                }
            }
        });
        Ok(GrpcResponse::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(output_rx),
        )))
    }
}

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Decode a protobuf message the way tonic's prost codec does.
fn decode<T: Message + Default>(bytes: &[u8]) -> Result<T, Status> {
    T::decode(bytes).map_err(|error| Status::internal(error.to_string()))
}

/// A table rpc's request as protojson fields.
fn request_fields<T: Message + Default + Serialize>(bytes: &[u8]) -> Result<Fields, Status> {
    match serde_json::to_value(decode::<T>(bytes)?) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Ok(Fields::new()),
        Err(error) => Err(super::V2Error::grpc_status_from_code(
            hya_api::error::Code::InvalidArgument,
            format!("invalid request fields: {error}"),
        )),
    }
}

/// A table rpc's protojson answer as its protobuf response.
fn response_message<T: Message + DeserializeOwned>(json: &[u8]) -> Result<Bytes, Status> {
    serde_json::from_slice::<T>(json)
        .map(|message| message.encode_to_vec().into())
        .map_err(|error| Status::internal(format!("decode response: {error}")))
}

/// gRPC message framing over protobuf bytes the binding encodes and
/// decodes itself.
#[derive(Clone, Copy, Default)]
struct RawCodec;

impl Codec for RawCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = Self;
    type Decoder = Self;

    fn encoder(&mut self) -> Self {
        Self
    }

    fn decoder(&mut self) -> Self {
        Self
    }
}

impl Encoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, item: Bytes, buf: &mut EncodeBuf<'_>) -> Result<(), Status> {
        buf.put_slice(&item);
        Ok(())
    }
}

impl Decoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, buf: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(buf.copy_to_bytes(buf.remaining())))
    }
}

/// The gRPC status of a failed dispatch: the stable code and message of
/// its `{"error": {...}}` body, `internal` for any other body.
fn status_from_error_body(body: &[u8]) -> Status {
    let value = serde_json::from_slice::<Value>(body).ok();
    let error = value.as_ref().and_then(|value| value.get("error"));
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .and_then(hya_api::error::Code::from_wire)
        .unwrap_or(hya_api::error::Code::Internal);
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| String::from_utf8_lossy(body).into_owned(), str::to_owned);
    super::V2Error::grpc_status_from_code(code, message)
}

/// What the in-process dispatch keeps of a gRPC call: tonic hands a
/// handler the message, metadata, and extensions, but the synthesized
/// router request starts empty, so the parts the router's guard and
/// handlers read are carried over explicitly.
#[derive(Clone, Debug, Default)]
struct Call {
    /// The call arrived through the relay ([`Origin::Relay`]).
    relay: bool,
    /// The TCP peer (`ConnectInfo`).
    peer: Option<std::net::SocketAddr>,
    /// `host` (the admitted `:authority`), `origin`, and `sec-fetch-*`.
    headers: http::HeaderMap,
}

/// The headers a gRPC call's dispatch forwards (besides `host`): the
/// browser markers the relay guard and the relay-control rpcs check, and the
/// removed `x-hya-directory` scope header, so the router's guard refuses it
/// on a binding used without [`crate::server::GrpcHostLayer`] too.
const FORWARDED_HEADERS: [&str; 5] = [
    "origin",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-dest",
    super::REMOVED_DIRECTORY_HEADER,
];

impl Call {
    fn of<T>(request: &GrpcRequest<T>) -> Self {
        let extensions = request.extensions();
        let peer = extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|axum::extract::ConnectInfo(peer)| *peer);
        let metadata = request.metadata().clone().into_headers();
        let mut headers = http::HeaderMap::new();
        if let Some(authority) = extensions.get::<crate::server::host::GrpcAuthority>() {
            headers.append(http::header::HOST, authority.0.clone());
        } else {
            for host in metadata.get_all(http::header::HOST) {
                headers.append(http::header::HOST, host.clone());
            }
        }
        for name in FORWARDED_HEADERS {
            if let Some(value) = metadata.get(name) {
                headers.insert(name, value.clone());
            }
        }
        Self {
            relay: Origin::of(extensions) == Origin::Relay,
            peer,
            headers,
        }
    }

    /// Put this context on the synthesized router request.
    fn apply(&self, request: &mut http::Request<Body>) {
        for (name, value) in &self.headers {
            request.headers_mut().insert(name, value.clone());
        }
        if self.relay {
            request.extensions_mut().insert(Origin::Relay);
        }
        if let Some(peer) = self.peer {
            request
                .extensions_mut()
                .insert(super::relay::GrpcPeer(peer));
        }
    }
}

/// Split a gRPC request into its dispatch context and message.
fn split<T>(request: GrpcRequest<T>) -> (Call, T) {
    (Call::of(&request), request.into_inner())
}

/// Request fields as non-empty query parameters. A repeated string field
/// becomes one `key=value` pair per element (`?paths=a&paths=b`). Nested
/// messages use dotted keys, matching the HTTP query contract.
fn query_of(fields: &Fields) -> Vec<(String, String)> {
    let mut query = Vec::new();
    for (key, value) in fields {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) if number.as_u64() != Some(0) => number.to_string(),
            Value::Bool(true) => String::from("true"),
            Value::Array(items) => {
                for item in items {
                    if let Value::String(text) = item
                        && !text.is_empty()
                    {
                        query.push((key.clone(), text.clone()));
                    }
                }
                continue;
            }
            Value::Object(nested) => {
                for (nested_key, nested_value) in query_of(nested) {
                    query.push((format!("{key}.{nested_key}"), nested_value));
                }
                continue;
            }
            _ => continue,
        };
        if !text.is_empty() {
            query.push((key.clone(), text));
        }
    }
    query
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// A path variable's value: the text of a string or number field.
fn field(fields: &Fields, name: &str) -> String {
    match fields.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

/// Build an engine call from gRPC fields; `session` is `None` for a global
/// endpoint.
fn bundle_api_call(
    bundle: String,
    session: Option<&str>,
    method: &str,
    path: String,
    query: std::collections::HashMap<String, String>,
    body: Option<hya_api::protobuf::Value>,
    body_json: Option<Vec<u8>>,
) -> Result<crate::engine::BundleApiCall, super::V2Error> {
    let session = session.map(super::session::parse_session).transpose()?;
    let method = super::bundle_api::parse_method(method)?;
    let body = match (body, body_json) {
        (Some(_), Some(_)) => {
            return Err(crate::engine::BundleApiError::BadRequest(
                "set only one of body and body_json".into(),
            )
            .into());
        }
        (None, Some(bytes)) => super::bundle_api::decode_body(&bytes)?,
        (Some(body), None) => serde_json::to_value(body)
            .map_err(|error| super::V2Error::internal(format!("decode body: {error}")))?,
        (None, None) => Value::Null,
    };
    Ok(crate::engine::BundleApiCall {
        bundle,
        method,
        session,
        path,
        query: query.into_iter().collect(),
        body,
    })
}

/// Refuse a relay-control call that did not come from the local owner:
/// through the relay, from a non-loopback peer, or from an unknown one
/// (fails closed).
fn require_loopback_peer(ctx: &Call) -> Result<(), Status> {
    if ctx.relay {
        return Err(Status::permission_denied(
            "relay control is loopback-only: refused for a request that arrived through the relay",
        ));
    }
    match ctx.peer {
        Some(peer) if peer.ip().is_loopback() => Ok(()),
        Some(_) => Err(Status::permission_denied(
            "relay control is loopback-only: refused for a non-loopback client",
        )),
        None => Err(Status::permission_denied(
            "relay control is loopback-only: refused for a request whose client address is unknown",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_response_status_and_fallback_are_stable() {
        use tonic::Code;

        for (body, code, wire_code, message) in [
            (
                &br#"{"error":{"code":"bundle_api_not_found","message":"missing"}}"#[..],
                Code::NotFound,
                "bundle_api_not_found",
                "missing",
            ),
            (
                br#"{"error":{"code":"session_busy","message":"session busy"}}"#,
                Code::FailedPrecondition,
                "session_busy",
                "session busy",
            ),
            (
                br#"{"error":{"code":"failed_precondition","message":"project still has sessions"}}"#,
                Code::FailedPrecondition,
                "failed_precondition",
                "project still has sessions",
            ),
            (
                br#"{"error":{"code":"unknown","message":"legacy error"}}"#,
                Code::Internal,
                "internal",
                "legacy error",
            ),
            (b"plain response", Code::Internal, "internal", "plain response"),
        ] {
            let status = status_from_error_body(body);
            assert_eq!(status.code(), code);
            assert_eq!(status.message(), message);
            assert_eq!(
                status
                    .metadata()
                    .get(super::super::V2Error::GRPC_ERROR_CODE_HEADER)
                    .and_then(|value| value.to_str().ok()),
                Some(wire_code)
            );
            assert!(status.details().is_empty());
        }
    }
}
