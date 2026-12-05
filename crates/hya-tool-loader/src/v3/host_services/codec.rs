//! Host-only conversions on top of the shared v3 codec.
use super::*;
// The bundle SDK compiles the same source as `hya_native_v3_wire::conversion`.
#[expect(
    dead_code,
    unused_imports,
    reason = "the host never decodes agents, projections, envelopes or bundles"
)]
#[path = "../../../../hya-native-v3-wire/src/codec.rs"]
mod shared;
use hya_domain as domain;
pub use shared::*;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

impl CodecAttachment for Attachment {
    fn owned(media: u32, bytes: Vec<u8>) -> Self {
        Attachment::Slab(Slab::new(media, bytes.into_boxed_slice()))
    }

    fn borrowed(media: u32, data: Vec<u8>) -> Self {
        Attachment::Bytes { media, data }
    }

    fn media(&self) -> u32 {
        match self {
            Attachment::Bytes { media, .. } => *media,
            Attachment::Slab(slab) => slab.media(),
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Attachment::Bytes { data, .. } => data,
            Attachment::Slab(slab) => slab.bytes(),
        }
    }
}

pub(super) fn path(bytes: Vec<u8>) -> PathBuf {
    std::ffi::OsString::from_vec(bytes).into()
}

pub(super) fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

/// Decode a native event appended by a bundle in the supplied session scope.
/// Attached (JSON) events are host-encoded only and cannot be appended.
pub fn decode_event<M>(
    packet: &Request<M>,
    session: domain::SessionId,
    value: w::Event,
) -> Result<domain::Event> {
    if matches!(value.payload, Some(w::event::Payload::AttachedEvent(_))) {
        return Err(invalid(
            "this event cannot be appended through the host interface",
        ));
    }
    shared::decode_event(packet, session, value)
}

pub(super) fn decode_http(value: i32) -> Result<domain::bundle::ApiMethod> {
    use domain::bundle::ApiMethod as Domain;
    use w::HttpMethod as Wire;
    Ok(match Wire::try_from(value) {
        Ok(Wire::Get) => Domain::Get,
        Ok(Wire::Post) => Domain::Post,
        Ok(Wire::Put) => Domain::Put,
        Ok(Wire::Patch) => Domain::Patch,
        Ok(Wire::Delete) => Domain::Delete,
        _ => return Err(invalid("unsupported HTTP method")),
    })
}

pub(super) fn summary<M>(
    packet: &mut Request<M>,
    value: abi::SessionSummaryMeta,
) -> Result<h::SessionSummary> {
    Ok(h::SessionSummary {
        session: value.session.to_string(),
        parent: value.parent.map(|id| id.to_string()),
        agent: value.agent.map(|agent| agent.0),
        model: value.model.as_ref().map(model),
        workdir: value.workdir.map(String::into_bytes),
        title: value.title,
        project: value.project.map(|id| id.to_string()),
        archived: value.archived,
        metadata: Some(json(packet, &value.metadata)?),
        event_count: value.event_count,
    })
}

pub(super) fn decode_api_call(
    packet: &Request<w::BundleApiCall>,
) -> Result<abi::BundleApiInvocation> {
    let call = &packet.message;
    Ok(abi::BundleApiInvocation {
        bundle: call.bundle.clone(),
        method: decode_http(call.method)?,
        session: call.session.as_deref().map(parse).transpose()?,
        path: call.path.clone(),
        query: call.query.clone().into_iter().collect(),
        body: body(packet, &call.body)?,
    })
}

pub(super) fn decode_permission_resource(
    resource: Option<w::PermissionResource>,
) -> Result<hya_tool::Resource> {
    use hya_tool::Resource;
    let resource = required(resource, "permission resource")?;
    let identifier = || required(resource.identifier, "resource identifier");
    Ok(match resource.kind.as_str() {
        "tool" => Resource::Tool(identifier()?),
        "path" => Resource::Path(match resource.path {
            Some(value) => String::from_utf8(value).map_err(|err| invalid(err.to_string()))?,
            None => identifier()?,
        }),
        "glob" => Resource::Glob(identifier()?),
        "command" => Resource::Command(identifier()?),
        "agent" => Resource::Agent(identifier()?),
        "url" => Resource::Url(identifier()?),
        "web_search" => Resource::WebSearch(identifier()?),
        "skill" => Resource::Skill(identifier()?),
        "any" => Resource::Any,
        _ => return Err(invalid("unknown permission resource kind")),
    })
}
