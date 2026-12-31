//! What a native bundle calls in the application: the bus, hooks and the
//! catalog that offline commands supply.
use std::sync::Arc;

use crate::app::host_runtime::AppHostRuntime;
use crate::bundle::RuntimeBundle;
use crate::tool_loader::{LoadedV3, V3LoadError};

pub(crate) mod bus;
pub(super) mod hooks;

/// Offline callers can supply a catalog only. Use the normal unconfigured
/// behavior for all other capabilities, including extension dispatch.
pub(super) fn offline_ports(
    host: impl crate::tool::host_runtime::ports::OfflineCatalogRead + 'static,
) -> crate::tool::host_runtime::ports::HostPorts {
    use crate::tool::host_runtime::{NoHost, ports::HostPorts};
    HostPorts {
        catalog: Arc::new(host),
        ..HostPorts::from_runtime(Arc::new(NoHost))
    }
}

pub(super) fn load_read_only(
    source: &RuntimeBundle,
    host: impl crate::tool::host_runtime::ports::OfflineCatalogRead + 'static,
) -> Result<LoadedV3, V3LoadError> {
    let mut rpc = crate::tool_loader::runtime_host_rpc_with_ports(
        &source.bundle().identity().id,
        offline_ports(host),
        None,
        None,
    );
    rpc.interfaces.push(crate::tool_loader::BUS_INTERFACE);
    let loaded = crate::tool_loader::load_bundle_v3_with_host(
        source.bundle(),
        source.native_cache_dir(),
        rpc,
    )?;
    loaded.manage_services_externally();
    Ok(loaded)
}

#[cfg(test)]
pub(super) mod fixture;
