//! What the application answers for the bundles that the bus loads.
use std::sync::Arc;
#[cfg(all(unix, feature = "native-v3"))]
use std::sync::Weak;

use crate::plugin::BusReverseHandler;
#[cfg(all(unix, feature = "native-v3"))]
use {
    crate::{
        CoreError,
        bundle::Bundle,
        hooks::HookEntry,
        load::native_rpc::{LazyLoaded, PeerSource},
        tool::host_runtime::{HostError, ports::HostPorts},
        tool_loader::{BusHost, PreparedApi},
    },
    futures::future::BoxFuture,
    hya_domain::domain::{Envelope, SessionId},
    hya_native_v3_wire::{ffi::StatusCode, rpc::CallError, wire::host::ConfigureRequest},
    tokio::sync::broadcast,
};

/// Sessions, turns and accounts belong to the application. The bus hands it
/// the calls that a loaded bundle makes to them.
pub trait HostServices: Send + Sync {
    /// Answer the bus calls of one plugin process.
    fn process_bus(self: Arc<Self>, bundle: String, instance: u64) -> Arc<dyn BusReverseHandler>;

    #[cfg(all(unix, feature = "native-v3"))]
    fn ports(self: Arc<Self>) -> HostPorts;

    #[cfg(all(unix, feature = "native-v3"))]
    fn prepared_api(self: Arc<Self>) -> Arc<dyn PreparedApi>;

    #[cfg(all(unix, feature = "native-v3"))]
    fn subscribe_events(
        &self,
        interest: Arc<dyn Fn(&Envelope) -> bool + Send + Sync>,
    ) -> Result<broadcast::Receiver<Envelope>, HostError>;

    /// Answer the bus calls of one native generation.
    #[cfg(all(unix, feature = "native-v3"))]
    fn native_bus(self: Arc<Self>, caller: Weak<LazyLoaded>) -> Arc<dyn BusHost>;

    /// Keep a session busy and its projection loaded until the lease is dropped.
    #[cfg(all(unix, feature = "native-v3"))]
    fn lease_session(&self, session: SessionId)
    -> BoxFuture<'_, Result<Box<dyn Send>, StatusCode>>;

    /// The hooks that a native bundle registered.
    #[cfg(all(unix, feature = "native-v3"))]
    fn native_hooks(
        self: Arc<Self>,
        bundle: &Bundle,
        peer: PeerSource<'_>,
        needs_approver: bool,
    ) -> Result<Vec<HookEntry>, CoreError>;

    /// The claim of one official generation on the stream limits.
    #[cfg(all(unix, feature = "native-v3"))]
    fn stream_governor(&self, bundle: &str) -> Arc<dyn StreamGovernor>;
}

/// One generation's claim on the stream limits of this process.
#[cfg(all(unix, feature = "native-v3"))]
pub trait StreamGovernor: Send + Sync {
    fn configure(&self, request: ConfigureRequest) -> Result<(), CallError>;
    /// Apply the configured limits once the generation serves new turns.
    fn publish(&self) -> Result<(), CoreError>;
    fn retire(&self);
}
