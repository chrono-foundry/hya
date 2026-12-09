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

#[tokio::test]
async fn undo_preserves_editor_saves_after_preflight() {
    use crate::core_kernel::kernel::file_snapshot::BatchBlobBudget;
    use hya_native_v3_wire::domain::{FileState, SessionId};

    let engine = engine().await;
    let session = SessionId::new();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "original").unwrap();
    let mut budget = BatchBlobBudget::load(engine.store(), session)
        .await
        .unwrap();
    let original = budget
        .snapshot_path(engine.store(), session, &file)
        .await
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    for (before, restored) in [
        (Some("tool"), FileState::Absent),
        (Some("tool"), original.clone()),
        (None, original),
    ] {
        if let Some(before) = before {
            std::fs::write(&file, before).unwrap();
        }
        let saved = budget
            .snapshot_path(engine.store(), session, &file)
            .await
            .unwrap();
        std::fs::write(&file, "edit").unwrap();

        let outcome = engine
            .restore_file(
                session,
                file.to_str().unwrap().into(),
                restored,
                saved,
                false,
                true,
            )
            .await;
        assert_eq!(
            outcome.error.as_deref(),
            Some("file changed during undo preflight; file left unchanged")
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "edit");
        std::fs::remove_file(&file).unwrap();
    }
}
