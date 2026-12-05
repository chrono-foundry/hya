#![allow(clippy::unwrap_used)]

use super::*;
use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use crate::engine::{CatalogScope, ScopeOverlay};

thread_local! {
    static HOLD: Cell<Option<Duration>> = const { Cell::new(None) };
}

pub(super) struct HoldTimer(Option<Instant>);

impl HoldTimer {
    pub(super) fn start() -> Self {
        Self(HOLD.get().map(|_| Instant::now()))
    }
}

impl Drop for HoldTimer {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            HOLD.set(Some(HOLD.get().unwrap() + start.elapsed()));
        }
    }
}

#[tokio::test]
#[ignore = "serial release measurement"]
async fn read_in_code_scope_eviction() {
    let engine = crate::engine::engine::read_in_code_tests::engine().await;
    let runtime = engine.runtime_registry();
    let scope = CatalogScope::Directory("benchmark-bind".into());
    const BINDS: u32 = 10_000;
    for sample in 0..5 {
        for (count, one_pop) in [(32, false), (1000, false), (32, true), (1000, true)] {
            engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
                max_directory_scopes: count + 1,
                ..Default::default()
            });
            // Seed half pinned and half idle, excluding the scope used for the bind.
            let keys: Vec<_> = (0..count)
                .map(|i| ScopeKey::Directory(format!("resident-{i}").into()))
                .collect();
            let pins: Vec<_> = keys[..count / 2]
                .iter()
                .map(|key| runtime.pin_catalog_scope(key.clone()).unwrap())
                .collect();
            for key in &keys[count / 2..] {
                drop(runtime.pin_catalog_scope(key.clone()));
            }
            // Keep the fixture cardinality fixed by replacing one idle entry
            // outside the measured section whenever the bind pops a victim.
            let overflow = ScopeKey::Directory("insert-idle".into());
            let mut idle = keys[count / 2..].to_vec();
            idle.insert(0, overflow);
            drop(
                engine
                    .bind_scope_runtime(&scope, Path::new(""))
                    .await
                    .unwrap(),
            );
            HOLD.set(Some(Duration::ZERO));
            for i in 0..BINDS {
                if one_pop {
                    drop(runtime.pin_catalog_scope(idle[i as usize % idle.len()].clone()));
                }
                drop(
                    engine
                        .bind_scope_runtime(&scope, Path::new(""))
                        .await
                        .unwrap(),
                );
            }
            let hold = HOLD.take().unwrap().as_secs_f64() * 1e9 / f64::from(BINDS);
            println!("eviction sample={sample} scopes={count} one_pop={one_pop} hold_ns={hold:.2}");
            drop(pins);
            engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
                idle_ttl: Duration::ZERO,
                ..Default::default()
            });
            engine.sweep_catalog_scopes();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_bindings_and_background_work_survive_eviction_across_1000_sessions() {
    const SESSIONS: usize = 1000;
    let engine = crate::engine::engine::read_in_code_tests::engine().await;
    let runtime = engine.runtime_registry();
    let overlay = ScopeOverlay::new(runtime.base_catalog());
    let mut sessions = Vec::with_capacity(SESSIONS);
    for i in 0..SESSIONS {
        let workdir = format!("/scope-stress/{i}");
        let session = engine
            .create(crate::engine::engine::CreateSession {
                parent: None,
                agent: hya_native_v3_wire::domain::AgentName::new("resident"),
                model: hya_native_v3_wire::domain::ModelRef::new("offline"),
                workdir: workdir.clone(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Temporary,
            })
            .await
            .unwrap();
        let key = ScopeKey::Directory(workdir.into());
        runtime.publish_scope(key.clone(), overlay.clone()).unwrap();
        sessions.push((session, key));
    }
    let ready = Arc::new(tokio::sync::Barrier::new(SESSIONS + 1));
    let finish = tokio_util::sync::CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::new();
    for (i, (session, key)) in sessions.iter().cloned().enumerate() {
        let engine = engine.clone();
        let ready = Arc::clone(&ready);
        let finish = finish.clone();
        tasks.spawn(async move {
            let ScopeKey::Directory(workdir) = &key else {
                unreachable!()
            };
            let binding = engine.bind_session_runtime(session, workdir).await.unwrap();
            let (binding, active_work) = if i % 2 == 0 {
                (
                    None,
                    engine.runtime_registry().pin_catalog_scope(key.clone()),
                )
            } else {
                (Some(binding), None)
            };
            ready.wait().await;
            finish.cancelled().await;
            assert!(engine.runtime_registry().scope_overlay(&key).is_some());
            drop((binding, active_work));
        });
    }
    tokio::time::timeout(Duration::from_secs(30), ready.wait())
        .await
        .unwrap();
    engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
        max_directory_scopes: 32,
        idle_ttl: Duration::ZERO,
        ..Default::default()
    });
    let mut churn = tokio::task::JoinSet::new();
    for i in 0..64 {
        let engine = engine.clone();
        let overlay = overlay.clone();
        churn.spawn(async move {
            let scope = CatalogScope::Directory(format!("/scope-churn/{i}").into());
            let binding = engine
                .bind_scope_runtime(&scope, Path::new(""))
                .await
                .unwrap();
            engine
                .runtime_registry()
                .publish_scope(scope.key(), overlay)
                .unwrap();
            drop(binding);
            engine.sweep_catalog_scopes();
        });
    }
    while let Some(result) = churn.join_next().await {
        result.unwrap();
    }
    assert_eq!(runtime.scope_keys().len(), SESSIONS);
    finish.cancel();
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    engine.sweep_catalog_scopes();
    assert!(runtime.scope_keys().is_empty());
}
