//! Compose native v3 reverse services and scope-routed bundle API endpoints.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_bundle::Bundle;
use hya_engine::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
    CoreError, SourceApi,
};
use hya_native_v3_wire::{
    dispatch::bundle::bundle_api,
    ffi::{MEDIA_JSON, STATUS_RESOURCE_EXHAUSTED},
    rpc::Packet,
    wire::{self as w, bundle as b},
};
use hya_proto::Event;
use hya_tool_loader::{Attachment, CallOptions, LoadedV3, Slab, V3Client, V3LoadError};
use serde_json::Value;

use crate::host_runtime::AppHostRuntime;

pub(crate) fn load(
    bundle: &Bundle,
    host: Option<&Arc<AppHostRuntime>>,
) -> Result<LoadedV3, V3LoadError> {
    let Some(host) = host else {
        return hya_tool_loader::load_bundle_v3(bundle);
    };
    hya_tool_loader::load_bundle_v3_with_host(
        bundle,
        hya_tool_loader::runtime_host_rpc(&bundle.identity().id, host.clone(), Some(host.clone())),
    )
}

struct Provider {
    bundle: String,
    client: V3Client,
    encoding: u32,
    handles: BTreeMap<String, u64>,
}

/// The APIs a v3 bundle declares and the provider that serves them.
type BundleApis = (Vec<SourceApi>, Arc<dyn BundleApiProvider>);

pub(crate) fn apis(bundle: &Bundle, loaded: &LoadedV3) -> Result<Option<BundleApis>, CoreError> {
    let declares_apis = bundle.runtime().is_some_and(|runtime| {
        runtime
            .capabilities
            .contains(&hya_bundle::PreparedNativeCapability::Apis)
    });
    let bundle = &bundle.identity().id;
    let invalid = |message| CoreError::Invalid(format!("bundle `{bundle}` native API: {message}"));
    let mut apis: Vec<SourceApi> = Vec::new();
    let mut handles = BTreeMap::new();
    for registration in &loaded.description.registrations {
        let Some(w::handshake::registration::Descriptor::Api(descriptor)) =
            &registration.descriptor
        else {
            continue;
        };
        for endpoint in &descriptor.endpoints {
            if handles
                .insert(endpoint.id.clone(), registration.handle)
                .is_some()
                || endpoint.id.is_empty()
            {
                return Err(invalid(format!(
                    "duplicate or empty endpoint id {:?}",
                    endpoint.id
                )));
            }
            let method = match w::HttpMethod::try_from(endpoint.method) {
                Ok(w::HttpMethod::Get) => ApiMethod::Get,
                Ok(w::HttpMethod::Post) => ApiMethod::Post,
                Ok(w::HttpMethod::Put) => ApiMethod::Put,
                Ok(w::HttpMethod::Patch) => ApiMethod::Patch,
                Ok(w::HttpMethod::Delete) => ApiMethod::Delete,
                _ => return Err(invalid(format!("unsupported method for {}", endpoint.id))),
            };
            let scope = match b::ApiScope::try_from(endpoint.scope) {
                Ok(b::ApiScope::Session) => ApiScope::Session,
                Ok(b::ApiScope::Global) => ApiScope::Global,
                _ => return Err(invalid(format!("missing scope for {}", endpoint.id))),
            };
            let path = ApiPathTemplate::parse(&endpoint.path)
                .map_err(|reason| invalid(reason.to_string()))?;
            if apis.iter().any(|existing| {
                existing.scope == scope
                    && existing.method == method
                    && existing.path.overlaps(&path)
            }) {
                return Err(invalid(format!(
                    "overlapping endpoint path {}",
                    endpoint.path
                )));
            }
            apis.push(SourceApi {
                id: endpoint.id.clone(),
                method,
                scope,
                path,
                description: endpoint.description.clone(),
                request_schema: None,
                response_schema: None,
            });
        }
    }
    if apis.is_empty() {
        return Ok(None);
    }
    if !declares_apis {
        return Err(invalid("registration requires the apis capability".into()));
    }
    apis.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Some((
        apis,
        Arc::new(Provider {
            bundle: bundle.clone(),
            client: loaded.client(),
            encoding: loaded.encoding as u32,
            handles,
        }),
    )))
}

#[async_trait::async_trait]
impl BundleApiProvider for Provider {
    async fn request(&self, request: BundleApiRequest) -> Result<BundleApiReply, String> {
        self.request_with_offers(request)
            .await
            .map(|(reply, _)| reply)
    }

    async fn request_with_offers(
        &self,
        request: BundleApiRequest,
    ) -> Result<(BundleApiReply, Vec<Event>), String> {
        use hya_native_v3_wire::rpc::{CallError, Encoded};
        let mut packet = Packet::new(b::HandleRequest {
            handle: self.handles[&request.api],
            api: request.api,
            method: match request.method {
                ApiMethod::Get => w::HttpMethod::Get,
                ApiMethod::Post => w::HttpMethod::Post,
                ApiMethod::Put => w::HttpMethod::Put,
                ApiMethod::Patch => w::HttpMethod::Patch,
                ApiMethod::Delete => w::HttpMethod::Delete,
            } as i32,
            scope: if request.session.is_some() {
                b::ApiScope::Session
            } else {
                b::ApiScope::Global
            } as i32,
            path: request.path,
            path_params: request.path_params.into_iter().collect(),
            query: request.query.into_iter().collect(),
            session: request.session.map(|id| id.to_string()),
            body: None,
        });
        if !request.body.is_null() {
            let bytes = serde_json::to_vec(&request.body).map_err(|error| error.to_string())?;
            packet.message.body = Some(
                packet
                    .attach(Attachment::Slab(Slab::new(
                        MEDIA_JSON,
                        bytes.into_boxed_slice(),
                    )))
                    .map_err(|error| error.to_string())?,
            );
        }
        let options = CallOptions {
            interface_id: bundle_api::ID,
            method_id: bundle_api::HANDLE.id.method,
            encoding: self.encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
        };
        let encoded = packet
            .encode(self.encoding)
            .map_err(|err| err.to_string())?;
        if encoded.message.len() > hya_tool_loader::HOST_MESSAGE_BYTES {
            return Err(CallError::from(STATUS_RESOURCE_EXHAUSTED).to_string());
        }
        let running = match request.session {
            Some(session) => self
                .client
                .invoke_for_session(session, options, encoded, None),
            None => self.client.invoke(options, encoded, None),
        }
        .map_err(|code| CallError::from(code).to_string())?;
        let response: Result<Encoded<Attachment>, CallError> = running.wait().await.into();
        let response = response.map_err(|err| err.to_string())?;
        if response.message.len() > hya_tool_loader::HOST_MESSAGE_BYTES {
            return Err(CallError::from(STATUS_RESOURCE_EXHAUSTED).to_string());
        }
        let response = response
            .decode::<w::BundleApiResult>(self.encoding)
            .map_err(|err| err.to_string())?;
        let decode = |reference: Option<w::AttachmentRef>| -> Result<Value, String> {
            let Some(reference) = reference else {
                return Ok(Value::Null);
            };
            let value = response
                .attachment(&reference)
                .map_err(|err| err.to_string())?;
            let (media, data) = match value {
                Attachment::Bytes { media, data } => (*media, data.as_slice()),
                Attachment::Slab(slab) => (slab.media(), slab.bytes()),
            };
            if media != MEDIA_JSON {
                return Err("expected JSON attachment".into());
            }
            serde_json::from_slice(data).map_err(|err| err.to_string())
        };
        let status = u16::try_from(response.message.status).map_err(|err| err.to_string())?;
        let body = decode(response.message.body)?;
        let mut events = Vec::new();
        if (200..300).contains(&status) {
            for event in &response.message.prepared_event_offers {
                events.push(Event::Extension {
                    session: event
                        .session
                        .parse::<hya_proto::SessionId>()
                        .map_err(|err| err.to_string())?,
                    bundle: self.bundle.clone(),
                    kind: event.kind.clone(),
                    payload: decode(event.payload)?,
                });
            }
        }
        Ok((BundleApiReply { status, body }, events))
    }
}

#[cfg(test)]
#[path = "native_v3_tests.rs"]
mod tests;
