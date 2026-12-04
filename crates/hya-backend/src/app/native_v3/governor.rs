//! Bundle startup configuration for the host's depth-reserved stream pools.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::core::CoreError;
use crate::engine::{SessionEngine, StreamGovernorPolicy};
use crate::tool_loader::Attachment;
#[cfg(test)]
use crate::tool_loader::{CallOptions, LoadedV3};
#[cfg(test)]
use hya_native_v3_wire::{dispatch::bundle::service, rpc::Encoded, wire::bundle as b};
use hya_native_v3_wire::{
    dispatch::host::stream_governor,
    ffi::*,
    rpc::{CallError, Packet},
    wire::{self as w, host as h},
};

const INTERFACE: &str = "hya.native.v3.host.StreamGovernor";

#[derive(Clone)]
pub(crate) struct Control {
    host_override: bool,
    default_policy: StreamGovernorPolicy,
    state: Arc<Mutex<State>>,
}

struct State {
    engine: Weak<SessionEngine>,
    owner: Option<Arc<Instance>>,
    candidate: Weak<Instance>,
    releasing_owner: bool,
}

pub(crate) struct Instance {
    id: String,
    policy: OnceLock<StreamGovernorPolicy>,
    retired: AtomicBool,
    published: AtomicBool,
}

impl Instance {
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }
}

impl Control {
    pub fn new(policy: StreamGovernorPolicy, host_override: bool) -> Self {
        Self {
            host_override,
            default_policy: policy,
            state: Arc::new(Mutex::new(State {
                engine: Weak::new(),
                owner: None,
                candidate: Weak::new(),
                releasing_owner: false,
            })),
        }
    }

    pub(crate) fn attach(&self, engine: &Arc<SessionEngine>) -> Result<(), CoreError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.host_override {
            engine.configure_host_stream_governor(self.default_policy)?;
        } else {
            engine.configure_stream_governor(self.default_policy)?;
        }
        state.engine = Arc::downgrade(engine);
        Ok(())
    }

    pub(crate) fn offer(
        &self,
        bundle_id: &str,
        mut rpc: crate::tool_loader::HostRpc,
    ) -> (crate::tool_loader::HostRpc, Arc<Instance>) {
        let instance = Arc::new(Instance {
            id: bundle_id.to_owned(),
            policy: OnceLock::new(),
            retired: AtomicBool::new(false),
            published: AtomicBool::new(false),
        });
        let caller = Arc::clone(&instance);
        let dispatch = rpc.dispatch.take();
        rpc.interfaces
            .push((INTERFACE, stream_governor::ID, stream_governor::REVISION));
        let control = self.clone();
        rpc.dispatch = Some(Arc::new(move |call, packet| {
            let control = control.clone();
            let dispatch = dispatch.clone();
            let instance = Arc::clone(&caller);
            Box::pin(async move {
                let options = call.options;
                if options.interface_id == stream_governor::ID {
                    if packet.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
                        return crate::tool_loader::Reply::new(STATUS_RESOURCE_EXHAUSTED, vec![]);
                    }
                    return stream_governor::dispatch(
                        &Configurator { control, instance },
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
        (rpc, instance)
    }

    pub(crate) fn publish(&self, instance: &Arc<Instance>) -> Result<(), CoreError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if instance.published.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(policy) = instance.policy.get()
            && state
                .candidate
                .upgrade()
                .is_some_and(|pending| Arc::ptr_eq(&pending, instance))
        {
            Self::apply(&mut state, instance, *policy)?;
            state.candidate = Weak::new();
        }
        instance.published.store(true, Ordering::Release);
        Ok(())
    }

    fn apply(
        state: &mut State,
        instance: &Arc<Instance>,
        policy: StreamGovernorPolicy,
    ) -> Result<(), CoreError> {
        if let Some(engine) = state.engine.upgrade() {
            engine.configure_host_stream_governor(policy)?;
        }
        if let Some(old) = state.owner.replace(Arc::clone(instance)) {
            old.retire();
        }
        Ok(())
    }

    pub(crate) fn stage_owner_transfer(
        &self,
        remains_installed: impl FnOnce(&str) -> bool,
    ) -> OwnerTransfer {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.releasing_owner = state
            .owner
            .as_ref()
            .is_some_and(|owner| !remains_installed(&owner.id));
        OwnerTransfer(self.clone())
    }

    pub(crate) fn retain_owner(
        &self,
        bundles: &hya_bundle::BundleCatalog,
    ) -> Result<(), CoreError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .owner
            .as_ref()
            .is_some_and(|owner| !bundles.is_official(&owner.id))
            && let Some(owner) = state.owner.take()
        {
            owner.retire();
            if let Some(engine) = state.engine.upgrade() {
                engine.reset_stream_governor(self.default_policy, self.host_override)?;
            }
        }
        Ok(())
    }

    fn configure(
        &self,
        instance: &Arc<Instance>,
        req: h::ConfigureRequest,
    ) -> Result<(), CallError> {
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
        if instance.retired.load(Ordering::Acquire) {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        let pending = state
            .candidate
            .upgrade()
            .filter(|pending| !pending.retired.load(Ordering::Acquire));
        let owner = state.owner.as_ref().filter(|_| !state.releasing_owner);
        if let Some(current) = pending
            .as_ref()
            .or(owner.filter(|owner| owner.id != instance.id))
        {
            return Err(CallError {
                code: STATUS_ALREADY_EXISTS,
                message: format!("stream governor already configured by {}", current.id),
                detail: vec![],
            });
        }
        let mut policy = self.default_policy;
        if !self.host_override {
            for (tier, limit) in policy.depths.iter_mut().zip(limits) {
                tier.streams = limit;
            }
        }
        instance
            .policy
            .set(policy)
            .map_err(|_| CallError::from(STATUS_ALREADY_EXISTS))?;
        if instance.published.load(Ordering::Acquire) {
            Self::apply(&mut state, instance, policy).map_err(|error| CallError {
                code: STATUS_INVALID_ARGUMENT,
                message: error.to_string(),
                detail: vec![],
            })?;
        } else {
            state.candidate = Arc::downgrade(instance);
        }
        Ok(())
    }
}

pub(crate) struct OwnerTransfer(Control);

impl Drop for OwnerTransfer {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .releasing_owner = false;
    }
}

struct Configurator {
    control: Control,
    instance: Arc<Instance>,
}

impl stream_governor::Handler<crate::tool_loader::Incoming, Attachment> for Configurator {
    async fn configure(
        &self,
        _: &crate::tool_loader::Incoming,
        packet: Packet<h::ConfigureRequest, Attachment>,
    ) -> Result<Packet<w::Empty, Attachment>, CallError> {
        self.control.configure(&self.instance, packet.message)?;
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn only_the_owner_can_configure_until_removed() {
        let control = Control::new(StreamGovernorPolicy::default(), false);
        let request = h::ConfigureRequest {
            tiers: (0..3)
                .map(|depth| h::StreamTier {
                    min_depth: depth,
                    max_depth: (depth < 2).then_some(depth),
                    capacity: 1,
                    reserved: 1,
                })
                .collect(),
            total_capacity: 3,
        };
        let instance = |id: &str| {
            Arc::new(Instance {
                id: id.into(),
                policy: OnceLock::new(),
                retired: AtomicBool::new(false),
                published: AtomicBool::new(false),
            })
        };
        let owner = instance("test/owner");
        let other = instance("test/other");
        control.configure(&owner, request.clone()).unwrap();
        let rejected = control.configure(&other, request.clone()).unwrap_err();
        assert_eq!(rejected.code, STATUS_ALREADY_EXISTS);
        control.publish(&owner).unwrap();
        let empty = hya_bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
        control.retain_owner(&empty).unwrap();
        let retired = control.configure(&owner, request.clone()).unwrap_err();
        assert_eq!(retired.code, STATUS_FAILED_PRECONDITION);
        control.configure(&other, request).unwrap();
    }
}
