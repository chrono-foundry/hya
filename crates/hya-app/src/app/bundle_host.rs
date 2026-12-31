//! What the bus asks of the application for a loaded bundle.
use std::sync::Arc;

use crate::app::host_runtime::AppHostRuntime;
use crate::app::process_bus::ProcessBusReverseHandler;
use crate::plugin::BusReverseHandler;
use hya_bus_host::load::HostServices;
#[cfg(all(unix, feature = "native-v3"))]
use {
    crate::{
        app::{
            native_rpc::{LazyLoaded, PeerSource},
            native_v3::{bus::Directory, hooks::hook_entries},
        },
        bundle::Bundle,
        core_kernel::CoreError,
        engine::hooks::HookEntry,
        tool::host_runtime::{HostError, ports},
        tool_loader::{BusHost, PreparedApi},
    },
    futures::future::BoxFuture,
    hya_bus_host::load::StreamGovernor,
    hya_domain::domain::{Envelope, SessionId},
    hya_native_v3_wire::ffi::{
        STATUS_FAILED_PRECONDITION, STATUS_INTERNAL, STATUS_NOT_FOUND, StatusCode,
    },
    std::sync::Weak,
    tokio::sync::broadcast,
};

impl HostServices for AppHostRuntime {
    fn process_bus(self: Arc<Self>, bundle: String, instance: u64) -> Arc<dyn BusReverseHandler> {
        Arc::new(ProcessBusReverseHandler::new(self, bundle, instance))
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn ports(self: Arc<Self>) -> ports::HostPorts {
        AppHostRuntime::ports(&self)
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn prepared_api(self: Arc<Self>) -> Arc<dyn PreparedApi> {
        self
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn subscribe_events(
        &self,
        interest: Arc<dyn Fn(&Envelope) -> bool + Send + Sync>,
    ) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe_filtered(interest))
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn native_bus(self: Arc<Self>, caller: Weak<LazyLoaded>) -> Arc<dyn BusHost> {
        Arc::new(Directory { host: self, caller })
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn lease_session(
        &self,
        session: SessionId,
    ) -> BoxFuture<'_, Result<Box<dyn Send>, StatusCode>> {
        Box::pin(async move {
            let engine = self.engine().map_err(|_| STATUS_FAILED_PRECONDITION)?;
            let exists = engine.store().session_exists(session).await;
            if !exists.map_err(|_| STATUS_INTERNAL)? {
                return Err(STATUS_NOT_FOUND);
            }
            let lease = engine.acquire_service_lease(session).await;
            let lease = lease.map_err(|_| STATUS_INTERNAL)?;
            let pin = engine.store().pin_projection(session);
            Ok(Box::new((lease, pin)) as Box<dyn Send>)
        })
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn native_hooks(
        self: Arc<Self>,
        bundle: &Bundle,
        peer: PeerSource<'_>,
        needs_approver: bool,
    ) -> Result<Vec<HookEntry>, CoreError> {
        hook_entries(peer, bundle, &self, needs_approver)
    }

    #[cfg(all(unix, feature = "native-v3"))]
    fn stream_governor(&self, bundle: &str) -> Arc<dyn StreamGovernor> {
        Arc::new(self.governor().claim(bundle))
    }
}
