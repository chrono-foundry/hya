#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use super::SessionEngine;
use crate::engine::EventBus;
use crate::tool::{PermissionPlane, PermissionPolicy};

pub(crate) async fn engine() -> SessionEngine {
    SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(crate::provider::ProviderRouter::new()),
        crate::engine::test_support::runtime(crate::engine::test_support::stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
}
