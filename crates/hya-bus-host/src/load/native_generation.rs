//! Negotiate a native descriptor and provider codecs before binding a live host.
pub mod bus;
pub mod descriptor_cache;

use crate::bundle::{Bundle, PreparedNativeCapability as Cap, RuntimeBundle};
use crate::load::native_rpc::{LazyLoaded, load_raw};
use crate::tool_loader::{HostRpc, LoadedV3, RUNTIME_HOST_INTERFACES, Reply};
use hya_native_v3_wire::{
    dispatch::{
        host::{self, stream_governor},
        provider::oauth_host,
    },
    ffi::*,
    wire as w,
};
use std::sync::{Arc, OnceLock};

pub const GOVERNOR_INTERFACE: (&str, u32, u32) = (
    "hya.native.v3.host.StreamGovernor",
    stream_governor::ID,
    stream_governor::REVISION,
);

pub fn declares_providers(bundle: &Bundle) -> bool {
    bundle
        .runtime()
        .is_some_and(|r| r.capabilities.contains(&Cap::Providers))
}

fn granted_of(loaded: &LoadedV3) -> Vec<u32> {
    [
        host::stream_governor::ID,
        host::bundle_storage::ID,
        host::event_bus::ID,
        host::rewrite_host::ID,
    ]
    .into_iter()
    .filter(|&id| loaded.granted(id))
    .collect()
}

// OAuth has an independent lifetime. An unmounted runtime must never
// intercept OAuth calls or accept session operations.
pub fn reverse_route<'a>(
    interface: u32,
    oauth: &'a OnceLock<HostRpc>,
    runtime: &'a OnceLock<HostRpc>,
) -> Result<&'a HostRpc, StatusCode> {
    let rpc = if interface == oauth_host::ID {
        oauth.get()
    } else {
        runtime.get()
    };
    rpc.filter(|rpc| rpc.dispatch.is_some())
        .ok_or(STATUS_UNAVAILABLE)
}

struct Offers {
    runtime: Arc<OnceLock<HostRpc>>,
    oauth: Arc<OnceLock<HostRpc>>,
    rpc: HostRpc,
}

impl Offers {
    fn new(bundle: &Bundle, official: bool) -> Self {
        let runtime = Arc::new(OnceLock::new());
        let oauth = Arc::new(OnceLock::new());
        let (rt, flows) = (Arc::clone(&runtime), Arc::clone(&oauth));
        let mut interfaces = RUNTIME_HOST_INTERFACES.to_vec();
        interfaces.push(crate::tool_loader::BUS_INTERFACE);
        interfaces.push((
            "hya.native.v3.host.RewriteHost",
            host::rewrite_host::ID,
            host::rewrite_host::REVISION,
        ));
        if official {
            interfaces.push(GOVERNOR_INTERFACE);
        }
        if declares_providers(bundle) {
            interfaces.push((
                "hya.native.v3.provider.OAuthHost",
                oauth_host::ID,
                oauth_host::REVISION,
            ));
        }
        let rpc = HostRpc::new(
            interfaces,
            Some(Arc::new(move |call, packet| {
                match reverse_route(call.options.interface_id, &flows, &rt) {
                    Ok(HostRpc {
                        dispatch: Some(d), ..
                    }) => d(call, packet),
                    _ => Box::pin(async { Reply::new(STATUS_UNAVAILABLE, vec![]) }),
                }
            })),
        );
        Self {
            runtime,
            oauth,
            rpc,
        }
    }
}

pub struct Negotiated {
    pub loaded: Arc<LazyLoaded>,
    pub runtime: Arc<OnceLock<HostRpc>>,
    /// Serves the OAuth calls of a bundle that provides models. The
    /// application sets it when it reads the registered protocols.
    pub oauth: Arc<OnceLock<HostRpc>>,
}

impl Negotiated {
    fn assemble(
        source: &RuntimeBundle,
        desc: Arc<w::handshake::DescribeResponse>,
        granted: Vec<u32>,
        eager: Option<Arc<LoadedV3>>,
        offers: Offers,
        official: bool,
    ) -> anyhow::Result<Self> {
        let Offers {
            runtime,
            oauth,
            rpc,
        } = offers;
        bus::validate(
            &desc,
            source
                .bundle()
                .runtime()
                .is_some_and(|r| r.capabilities.contains(&Cap::Apis)),
        )?;
        let loaded = Arc::new(LazyLoaded::new(desc, granted, eager, {
            let source = source.clone();
            move |lazy| {
                let raw = load_raw(&source, rpc.clone()).map_err(|e| e.to_string())?;
                if raw.description.capability_offers != lazy.description.capability_offers
                    || raw.description.mount_offers != lazy.description.mount_offers
                    || ((!lazy.description.capability_offers.is_empty()
                        || !lazy.description.mount_offers.is_empty())
                        && (raw.description.exports != lazy.description.exports
                            || raw.description.requires != lazy.description.requires
                            || raw.description.optional != lazy.description.optional))
                {
                    lazy.bus.invalidate();
                    if let Some(pending) = descriptor_cache::prepare_entry(
                        source.bundle(),
                        official,
                        &raw.description,
                        granted_of(&raw),
                    ) {
                        descriptor_cache::store_batch(vec![pending]);
                    }
                    return Err("hya-bus descriptor changed during activation".into());
                }
                Ok(raw)
            }
        }));
        Ok(Self {
            loaded,
            runtime,
            oauth,
        })
    }

    pub fn load(source: &RuntimeBundle, official: bool) -> anyhow::Result<Self> {
        let (neg, pending) = Self::load_eager_with_pending(source, official)?;
        if let Some(p) = pending {
            descriptor_cache::store_batch(vec![p]);
        }
        Ok(neg)
    }

    pub fn load_eager_with_pending(
        source: &RuntimeBundle,
        official: bool,
    ) -> anyhow::Result<(Self, Option<descriptor_cache::PendingDescriptor>)> {
        let bundle = source.bundle();
        let offers = Offers::new(bundle, official);
        let raw = Arc::new(load_raw(source, offers.rpc.clone())?);
        let granted = granted_of(&raw);
        let pending =
            descriptor_cache::prepare_entry(bundle, official, &raw.description, granted.clone());
        let desc = Arc::new(raw.description.clone());
        Ok((
            Self::assemble(source, desc, granted, Some(raw), offers, official)?,
            pending,
        ))
    }

    pub fn cached(source: &RuntimeBundle, official: bool) -> anyhow::Result<Option<Self>> {
        let bundle = source.bundle();
        crate::tool_loader::check_bundle_v3_compatibility(bundle)?;
        if !crate::tool_loader::has_v3_library_available(bundle, source.native_cache_dir()) {
            return Ok(None);
        }
        let Some(c) = descriptor_cache::lookup(bundle, official) else {
            return Ok(None);
        };
        let offers = Offers::new(bundle, official);
        Ok(Some(Self::assemble(
            source,
            c.description,
            c.granted_interfaces,
            None,
            offers,
            official,
        )?))
    }
}
