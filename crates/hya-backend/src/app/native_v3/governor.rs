//! Bundle startup configuration for the host's depth-reserved stream pools.

use std::sync::{Arc, Mutex, Weak};

#[cfg(test)]
use super::AppHostRuntime;
use crate::core::CoreError;
use crate::engine::{SessionEngine, StreamGovernorPolicy};
use crate::tool_loader::Attachment;
#[cfg(test)]
use crate::tool_loader::{CallOptions, LoadedV3, V3LoadError};
#[cfg(test)]
use hya_native_v3_wire::{dispatch::bundle::service, rpc::Encoded, wire::bundle as b};
use hya_native_v3_wire::{
    dispatch::host::stream_governor,
    ffi::*,
    rpc::{CallError, Packet},
    wire::{self as w, host as h},
};

const INTERFACE: &str = "hya.native.v3.host.StreamGovernor";

pub(crate) struct Control {
    host_override: bool,
    state: Mutex<State>,
}

struct State {
    engine: Weak<SessionEngine>,
    policy: StreamGovernorPolicy,
    owner: Option<String>,
}

impl Control {
    pub(crate) fn new(policy: StreamGovernorPolicy, host_override: bool) -> Self {
        Self {
            host_override,
            state: Mutex::new(State {
                engine: Weak::new(),
                policy,
                owner: None,
            }),
        }
    }

    pub(crate) fn attach(&self, engine: &Arc<SessionEngine>) -> Result<(), CoreError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.host_override || state.owner.is_some() {
            engine.configure_host_stream_governor(state.policy)?;
        } else {
            engine.configure_stream_governor(state.policy)?;
        }
        state.engine = Arc::downgrade(engine);
        Ok(())
    }

    pub(crate) fn offer(
        self: &Arc<Self>,
        bundle_id: &str,
        mut rpc: crate::tool_loader::HostRpc,
    ) -> crate::tool_loader::HostRpc {
        let id = bundle_id.to_owned();
        let dispatch = rpc.dispatch.take();
        rpc.interfaces
            .push((INTERFACE, stream_governor::ID, stream_governor::REVISION));
        let control = self.clone();
        rpc.dispatch = Some(Arc::new(move |call, packet| {
            let control = control.clone();
            let dispatch = dispatch.clone();
            let id = id.clone();
            Box::pin(async move {
                let options = call.options;
                if options.interface_id == stream_governor::ID {
                    if packet.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
                        return crate::tool_loader::Reply::new(STATUS_RESOURCE_EXHAUSTED, vec![]);
                    }
                    return stream_governor::dispatch(
                        &Configurator { control, id },
                        &call,
                        stream_governor::REVISION,
                        options.method_id,
                        options.encoding,
                        packet,
                    )
                    .await
                    .into();
                }
                match dispatch {
                    Some(dispatch) => dispatch(call, packet).await,
                    None => crate::tool_loader::Reply::new(STATUS_UNIMPLEMENTED, vec![]),
                }
            })
        }));
        rpc
    }

    #[cfg(test)]
    pub(crate) fn load(
        self: &Arc<Self>,
        bundle: &hya_bundle::Bundle,
        host: &Arc<AppHostRuntime>,
    ) -> Result<LoadedV3, V3LoadError> {
        let id = bundle.identity().id.clone();
        let events = Arc::clone(host);
        let rpc = crate::tool_loader::runtime_host_rpc_with_events(
            &id,
            host.clone(),
            Some(host.clone()),
            Some(Arc::new(move |interest| {
                events.subscribe_native_events(interest)
            })),
        );
        crate::tool_loader::load_bundle_v3_with_host(bundle, self.offer(&id, rpc))
    }

    fn configure(&self, owner: &str, req: h::ConfigureRequest) -> Result<(), CallError> {
        let invalid = || CallError {
            code: STATUS_INVALID_ARGUMENT,
            message: concat!(
                "expected fixed positive capacities for depths 0, 1 and 2+, ",
                "with total_capacity equal to their sum",
            )
            .into(),
            detail: vec![],
        };
        let mut limits = [0; 3];
        for tier in req.tiers {
            let depth = tier.min_depth as usize;
            if depth >= limits.len()
                || limits[depth] != 0
                || tier.capacity == 0
                || tier.reserved != tier.capacity
                || tier.max_depth != (depth < 2).then_some(tier.min_depth)
            {
                return Err(invalid());
            }
            limits[depth] = tier.capacity;
        }
        if limits.contains(&0)
            || limits.iter().copied().try_fold(0_u32, u32::checked_add) != Some(req.total_capacity)
        {
            return Err(invalid());
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = &state.owner {
            return Err(CallError {
                code: STATUS_ALREADY_EXISTS,
                message: format!("stream governor already configured by {current}"),
                detail: vec![],
            });
        }
        let mut policy = state.policy;
        if !self.host_override {
            for (tier, limit) in policy.depths.iter_mut().zip(limits) {
                tier.streams = limit;
            }
        }
        if let Some(engine) = state.engine.upgrade() {
            engine
                .configure_host_stream_governor(policy)
                .map_err(|error| CallError {
                    code: STATUS_INVALID_ARGUMENT,
                    message: error.to_string(),
                    detail: vec![],
                })?;
        }
        state.policy = policy;
        state.owner = Some(owner.into());
        Ok(())
    }
}

struct Configurator {
    control: Arc<Control>,
    id: String,
}

impl stream_governor::Handler<crate::tool_loader::Incoming, Attachment> for Configurator {
    async fn configure(
        &self,
        _: &crate::tool_loader::Incoming,
        packet: Packet<h::ConfigureRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        self.control.configure(&self.id, packet.message)?;
        Ok(Packet::default())
    }
}

/// Start the services exported by a bundle that negotiated governor configuration.
/// The loaded generation owns their Stop calls, including on partial startup failure.
#[cfg(test)]
pub(crate) async fn start_governor_services(loaded: &LoadedV3) -> Result<(), CoreError> {
    if !loaded.granted(stream_governor::ID) {
        return Ok(());
    }
    let client = loaded.client();
    let encoding = loaded.encoding as u32;
    let invalid = |detail| {
        CoreError::Invalid(format!(
            "bundle `{}` startup: {detail}",
            loaded.description.bundle_id
        ))
    };
    for &(_, handle) in loaded
        .registrations
        .iter()
        .filter(|(id, _)| *id == service::ID)
    {
        let options = CallOptions {
            interface_id: service::ID,
            method_id: service::START.id.method,
            encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
        };
        let packet = Packet::new(b::ExportRef { handle })
            .encode(encoding)
            .map_err(|error| invalid(error.to_string()))?;
        let call = client
            .invoke(options, packet, None)
            .map_err(|code| invalid(format!("status {code}")))?;
        let id = call.id();
        let reply = match tokio::time::timeout(std::time::Duration::from_secs(5), call.wait()).await
        {
            Ok(reply) => reply,
            Err(_) => {
                client.cancel(id);
                return Err(invalid("service start deadline exceeded".into()));
            }
        };
        let _: Packet<w::Empty, Attachment> = Result::<Encoded<Attachment>, CallError>::from(reply)
            .and_then(|packet| packet.decode(encoding))
            .map_err(|error| invalid(error.to_string()))?;
    }
    Ok(())
}
