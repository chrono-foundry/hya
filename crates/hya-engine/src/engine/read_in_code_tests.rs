#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use super::SessionEngine;
use crate::EventBus;
use hya_tool::{PermissionPlane, PermissionRules};

pub(super) async fn engine() -> SessionEngine {
    SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(hya_provider::ProviderRouter::new()),
        crate::test_support::runtime(crate::test_support::stand_in_registry()),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    )
}
