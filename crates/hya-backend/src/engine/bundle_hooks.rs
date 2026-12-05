use crate::engine::hooks::{HookChain, HookEntry};
use crate::tool::{Action, Decision, PermissionInterceptor, Resource};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::SessionId;
use std::sync::Arc;

pub(crate) fn restricted_sidecar_hooks(entry: HookEntry) -> Arc<HookChain> {
    let refs =
        ["event", "tool.execute.before", "tool.execute.after"].map(|k| format!("sidecar/hook/{k}"));
    Arc::new(HookChain::new(vec![entry.restrict(&refs)]))
}

pub(crate) struct BundlePermissionInterceptor(Arc<HookChain>);
impl BundlePermissionInterceptor {
    pub(crate) fn new(chain: Arc<HookChain>) -> Self {
        Self(chain)
    }
}
impl PermissionInterceptor for BundlePermissionInterceptor {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        self.0.permission_identity()
    }
    fn intercept<'a>(
        &'a self,
        s: Option<SessionId>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move { self.0.permission_ask(s, a, r).await })
    }
}
