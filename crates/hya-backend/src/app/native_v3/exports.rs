use futures::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::sync::{Arc, Mutex, Weak};

use crate::bundle::{Bundle, PreparedNativeCapability as Capability};
use crate::engine::{PushService, ServiceLease};
use crate::tool::handle::{DynamicUriContent, DynamicUriCtx, DynamicUriHandler, HandleError};
use crate::tool::host_runtime::{DriverReport, DriverRequest, HostError, NativeDriver};
use crate::tool_loader::{Attachment, HostRpc, Incoming, Reply};
use hya_native_v3_wire::domain::SessionId;
use hya_native_v3_wire::{
    dispatch::{
        bundle::{driver, post_write, rewriter, service, uri_handler},
        host::busy_leases,
    },
    ffi::{MEDIA_TEXT, STATUS_FAILED_PRECONDITION, STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND},
    rpc::{CallError, Packet},
    wire::{self as w, bundle as b, host as h},
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use crate::tool::host_runtime::ServiceHealth;

use super::{LazyLoaded, Peer, attach_json, decode_json};
use crate::app::host_runtime::AppHostRuntime;

#[derive(Default)]
pub(super) struct Leases(Mutex<LeaseState>);

#[derive(Default)]
struct LeaseState {
    live: HashSet<u64>,
    next: u64,
    held: HashMap<u64, (u64, ServiceLease, crate::store::ProjectionPinGuard)>,
}

impl Leases {
    pub(super) fn offer(self: &Arc<Self>, mut rpc: HostRpc, host: Arc<AppHostRuntime>) -> HostRpc {
        let Some(next) = rpc.dispatch.take() else {
            unreachable!("runtime services provide a dispatcher");
        };
        let leases = self.clone();
        rpc.dispatch = Some(Arc::new(move |call, packet| {
            let handler = BusyHost {
                leases: leases.clone(),
                host: host.clone(),
            };
            let next = next.clone();
            Box::pin(async move {
                let o = call.options;
                if o.interface_id != busy_leases::ID {
                    return next(call, packet).await;
                }
                if packet.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
                    return Reply::from(Err(CallError::from(
                        hya_native_v3_wire::ffi::STATUS_RESOURCE_EXHAUSTED,
                    )));
                }
                Reply::from(
                    busy_leases::dispatch(
                        &handler,
                        &call,
                        busy_leases::REVISION,
                        o.method_id,
                        o.encoding,
                        packet,
                    )
                    .await,
                )
            })
        }));
        rpc
    }

    fn retire(&self, handle: u64) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.live.remove(&handle);
        state.held.retain(|_, (owner, _, _)| *owner != handle);
    }
}

struct BusyHost {
    leases: Arc<Leases>,
    host: Arc<AppHostRuntime>,
}

impl busy_leases::Handler<Incoming, Attachment> for BusyHost {
    async fn acquire(
        &self,
        _: &Incoming,
        input: Packet<h::AcquireRequest, Attachment>,
    ) -> Result<Packet<h::AcquireResponse, Attachment>, CallError> {
        let session: SessionId = input
            .message
            .session
            .parse()
            .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        let engine = self.host.engine().map_err(|_| STATUS_FAILED_PRECONDITION)?;
        if !engine
            .store()
            .session_exists(session)
            .await
            .map_err(|_| hya_native_v3_wire::ffi::STATUS_INTERNAL)?
        {
            return Err(STATUS_NOT_FOUND.into());
        }
        let activity = engine
            .acquire_service_lease(session)
            .await
            .map_err(|_| hya_native_v3_wire::ffi::STATUS_INTERNAL)?;
        let mut state = self
            .leases
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let handle = input.message.service_handle;
        if !state.live.contains(&handle) {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        state.next += 1;
        let lease = state.next;
        state.held.insert(
            lease,
            (handle, activity, engine.store().pin_projection(session)),
        );
        Ok(Packet::new(h::AcquireResponse { lease }))
    }

    async fn release(
        &self,
        _: &Incoming,
        input: Packet<h::ReleaseRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        drop(
            self.leases
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .held
                .remove(&input.message.lease)
                .ok_or(STATUS_NOT_FOUND)?,
        );
        Ok(Packet::new(w::Empty {}))
    }
}

pub(crate) struct Service {
    name: String,
    handle: u64,
    peer: Peer,
    leases: Weak<Leases>,
    lifecycle: tokio::sync::Mutex<bool>,
}

impl Service {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) async fn start(&self) -> Result<(), HostError> {
        let mut started = self.lifecycle.lock().await;
        if *started {
            return Ok(());
        }
        let leases = self
            .leases
            .upgrade()
            .ok_or_else(|| HostError::Unavailable("service generation is closed".into()))?;
        leases
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live
            .insert(self.handle);
        let reply = self
            .peer
            .call_lifecycle(
                service::START,
                Packet::new(b::ExportRef {
                    handle: self.handle,
                }),
            )
            .await;
        if let Err(error) = reply {
            leases.retire(self.handle);
            return Err(error);
        }
        if let Some((client, _)) = self.peer.try_resolved() {
            client.record_service_running(self.handle, true);
        }
        *started = true;
        Ok(())
    }

    pub(crate) async fn stop(
        &self,
        cause: hya_native_v3_wire::domain::FinishCause,
    ) -> Result<(), HostError> {
        let mut started = self.lifecycle.lock().await;
        if !*started {
            return Ok(());
        }
        let cause = match cause {
            hya_native_v3_wire::domain::FinishCause::UserCancel => w::FinishCause::UserCancel,
            hya_native_v3_wire::domain::FinishCause::Shutdown => w::FinishCause::Shutdown,
            hya_native_v3_wire::domain::FinishCause::LeaderFailed => w::FinishCause::LeaderFailed,
            hya_native_v3_wire::domain::FinishCause::Interrupted => w::FinishCause::Interrupted,
            hya_native_v3_wire::domain::FinishCause::ProviderError => w::FinishCause::ProviderError,
            hya_native_v3_wire::domain::FinishCause::Archived => w::FinishCause::Archived,
            hya_native_v3_wire::domain::FinishCause::Other => w::FinishCause::Other,
        };
        let reply = self
            .peer
            .call_lifecycle(
                service::STOP,
                Packet::new(b::StopRequest {
                    handle: self.handle,
                    cause: Some(cause as i32),
                }),
            )
            .await;
        if let Some(leases) = self.leases.upgrade() {
            leases.retire(self.handle);
        }
        *started = false;
        if reply.is_ok()
            && let Some((client, _)) = self.peer.try_resolved()
        {
            client.record_service_running(self.handle, false);
        }
        reply.map(|_| ())
    }

    #[cfg(test)]
    pub(crate) async fn health(&self) -> Result<ServiceHealth, HostError> {
        let reply = self
            .peer
            .call(
                service::HEALTH,
                Packet::new(b::ExportRef {
                    handle: self.handle,
                }),
                None,
                None,
            )
            .await?;
        Ok(ServiceHealth {
            healthy: reply.message.healthy,
            details: decode_json(&reply, reply.message.details.as_ref())?,
            status: reply.message.status,
        })
    }

    fn session(&self, session: SessionId) -> Packet<b::ServiceSession, Attachment> {
        Packet::new(b::ServiceSession {
            handle: self.handle,
            session: session.to_string(),
        })
    }
}

// The session methods are optional: a service that leaves them
// unimplemented runs no session-scoped work.
impl PushService for Service {
    fn cancel_session<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            Ok(self
                .peer
                .call_optional(
                    service::CANCEL_SESSION,
                    self.session(session),
                    Some(session),
                )
                .await?
                .is_some_and(|reply| reply.message.signalled))
        })
    }

    fn wait_session_idle<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            self.peer
                .call_optional(
                    service::WAIT_SESSION_IDLE,
                    self.session(session),
                    Some(session),
                )
                .await?;
            Ok(())
        })
    }
}

struct Driver {
    peer: Peer,
    handle: u64,
    name: String,
}

impl NativeDriver for Driver {
    fn name(&self) -> &str {
        &self.name
    }

    fn run<'a>(
        &'a self,
        request: DriverRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<DriverReport, HostError>> {
        Box::pin(async move {
            let mut packet = Packet::new(b::RunRequest {
                handle: self.handle,
                session: request.session.to_string(),
                agent: request.agent.map(|agent| agent.to_string()),
                model: request
                    .model
                    .as_ref()
                    .map(|model| {
                        let (provider, name) = model
                            .as_str()
                            .split_once('/')
                            .filter(|(provider, name)| !provider.is_empty() && !name.is_empty())
                            .ok_or_else(|| {
                                HostError::InvalidInput(format!(
                                    "driver model `{model}` must have the form provider/model"
                                ))
                            })?;
                        Ok::<_, HostError>(w::ModelRef {
                            provider: provider.into(),
                            model: name.into(),
                            reasoning: None,
                        })
                    })
                    .transpose()?,
                workdir: request.workdir.as_os_str().as_bytes().to_vec(),
                args: None,
                read_only: false,
            });
            packet.message.args = attach_json(&mut packet, &request.args)?;
            let reply = self
                .peer
                .call(driver::RUN, packet, Some(request.session), Some(&cancel))
                .await?
                .message;
            Ok(DriverReport {
                stdout: reply.stdout,
                stderr: reply.stderr,
                exit_code: reply.exit_code,
            })
        })
    }
}

struct Uri {
    peer: Peer,
    handle: u64,
    descriptor: b::UriRegistration,
}

fn uri_context(ctx: &DynamicUriCtx<'_>, bundle: &str) -> b::UriContext {
    b::UriContext {
        session: ctx.session.map(|id| id.to_string()),
        fence: ctx
            .actor_claim
            .map(|claim| crate::tool_loader::wire_actor_claim(claim, bundle)),
        workdir: ctx.workdir.as_os_str().as_bytes().to_vec(),
    }
}

fn handle_error(error: HostError) -> HandleError {
    match error {
        HostError::NotFound(msg) => HandleError::NotFound(msg),
        HostError::InvalidInput(msg) => HandleError::MalformedPath(msg),
        HostError::PermissionDenied(msg) => HandleError::PermissionDenied(msg),
        other => HandleError::Handler(other.to_string()),
    }
}

impl Uri {
    async fn read(
        &self,
        ctx: DynamicUriCtx<'_>,
        uri: &str,
    ) -> Result<DynamicUriContent, HostError> {
        let reply = self
            .peer
            .call(
                uri_handler::READ,
                Packet::new(b::UriReadRequest {
                    handle: self.handle,
                    context: Some(uri_context(&ctx, &self.peer.bundle)),
                    uri: uri.into(),
                }),
                ctx.session,
                None,
            )
            .await?;
        let reference = reply
            .message
            .body
            .as_ref()
            .ok_or_else(|| HostError::InvalidInput("missing URI body".into()))?;
        let (_, data) = super::attachment(&reply, reference)?;
        Ok(DynamicUriContent {
            body: std::str::from_utf8(data)
                .map_err(|e| HostError::InvalidInput(e.to_string()))?
                .into(),
            media_type: reply.message.media_type.clone(),
            metadata: decode_json(&reply, reply.message.metadata.as_ref())?,
        })
    }

    async fn write(
        &self,
        ctx: DynamicUriCtx<'_>,
        uri: &str,
        content: &str,
    ) -> Result<Value, HostError> {
        if !self.descriptor.writable {
            return Err(HostError::PermissionDenied(format!("{uri} is read-only")));
        }
        let mut packet = Packet::new(b::WriteRequest {
            handle: self.handle,
            context: Some(uri_context(&ctx, &self.peer.bundle)),
            uri: uri.into(),
            content: None,
        });
        packet.message.content = Some(
            packet
                .attach(Attachment::Bytes {
                    media: MEDIA_TEXT,
                    data: content.as_bytes().to_vec(),
                })
                .map_err(super::rpc_error)?,
        );
        let reply = self
            .peer
            .call(uri_handler::WRITE, packet, ctx.session, None)
            .await?;
        Ok(decode_json(&reply, reply.message.result.as_ref())?.unwrap_or(Value::Null))
    }
}

impl DynamicUriHandler for Uri {
    fn scheme(&self) -> &str {
        &self.descriptor.scheme
    }

    fn writable(&self) -> bool {
        self.descriptor.writable
    }

    fn read<'a>(
        &'a self,
        ctx: DynamicUriCtx<'a>,
        uri: &'a str,
    ) -> BoxFuture<'a, Result<DynamicUriContent, HandleError>> {
        Box::pin(async move { Uri::read(self, ctx, uri).await.map_err(handle_error) })
    }

    fn write<'a>(
        &'a self,
        ctx: DynamicUriCtx<'a>,
        uri: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<Value, HandleError>> {
        Box::pin(async move {
            Uri::write(self, ctx, uri, content)
                .await
                .map_err(handle_error)
        })
    }
}

pub(super) fn exports(
    bundle: &Bundle,
    loaded: &Arc<LazyLoaded>,
    leases: &Arc<Leases>,
    rewrites: &Arc<super::rewrite::Scopes>,
) -> Result<(super::Registrations, Vec<Arc<Service>>), HostError> {
    let mut registrations = super::Registrations::default();
    let mut services = Vec::new();
    let mut names = HashSet::new();
    let peer = Peer::new(loaded);
    for export in &loaded.description.exports {
        let (interface, capability) = match export.interface.as_str() {
            "hya.native.v3.bundle.Service" => (service::ID, Capability::Services),
            "hya.native.v3.bundle.Driver" => (driver::ID, Capability::Drivers),
            "hya.native.v3.bundle.Rewriter" => (rewriter::ID, Capability::Rewriters),
            "hya.native.v3.bundle.PostWrite" => (post_write::ID, Capability::Tools),
            _ => continue,
        };
        super::require(bundle, capability)?;
        if export.name.trim().is_empty() || !names.insert((interface, &export.name)) {
            return Err(HostError::InvalidInput(format!(
                "invalid or repeated {interface} export name {:?}",
                export.name
            )));
        }
        if interface == service::ID {
            services.push(Arc::new(Service {
                name: export.name.clone(),
                handle: export.handle,
                peer: peer.clone(),
                leases: Arc::downgrade(leases),
                lifecycle: tokio::sync::Mutex::new(false),
            }));
        } else if interface == rewriter::ID {
            registrations
                .rewriters
                .push(Arc::new(super::rewrite::NativeRewriter {
                    peer: peer.clone(),
                    handle: export.handle,
                    scopes: rewrites.clone(),
                }));
        } else if interface == post_write::ID {
            registrations
                .post_write_normalizers
                .push(Arc::new(super::rewrite::Normalizer {
                    peer: peer.clone(),
                    handle: export.handle,
                }));
        } else {
            registrations.drivers.push(Arc::new(Driver {
                peer: peer.clone(),
                handle: export.handle,
                name: export.name.clone(),
            }));
        }
    }
    for registration in &loaded.description.registrations {
        if let Some(w::handshake::registration::Descriptor::Uri(descriptor)) =
            &registration.descriptor
        {
            super::require(bundle, Capability::Schemas)?;
            registrations.uri_handlers.push((
                descriptor.description.clone(),
                Arc::new(Uri {
                    peer: peer.clone(),
                    handle: registration.handle,
                    descriptor: descriptor.clone(),
                }),
            ));
        }
    }
    Ok((registrations, services))
}
