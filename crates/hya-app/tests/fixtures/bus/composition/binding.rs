//! Two competing first turns must observe the same complete publication.
use super::*;
use crate::app::engine_modules::wire;
use crate::app::{InstalledSource, RegistryRead, installed_source::VerifiedRegistrySnapshot};
use crate::bundle::TrustTier;
use hya_domain::domain::{Projection, context::COMPACT_CONTEXT_MARKER};
use std::sync::{Mutex, Weak, atomic::AtomicBool};
use tokio::sync::Notify;

// Exercise an origin change at the verified snapshot boundary. All peer
// packages, manifests, installations and calls go through the normal adapters.
struct Snapshots {
    registry: BundleRegistry,
    official: AtomicBool,
}
#[async_trait::async_trait]
impl RegistryRead for Snapshots {
    async fn generation(&self) -> anyhow::Result<u64> {
        Ok(
            2 * self.registry.generation().await?
                + u64::from(self.official.load(Ordering::Relaxed)),
        )
    }
    async fn verified_profile(&self, p: &str) -> anyhow::Result<VerifiedRegistrySnapshot> {
        let mut view = self.registry.verified_profile(p).await?;
        let official = self.official.load(Ordering::Relaxed);
        view.generation = 2 * view.generation + u64::from(official);
        if official {
            for catalog in &mut view.bundles {
                if matches!(catalog.bundle().identity().id.as_str(), NATIVE | PROCESS) {
                    Arc::make_mut(catalog).set_verified_trust(TrustTier::Official);
                }
            }
        }
        Ok(view)
    }
}

struct Bindings {
    refresh: Arc<InstalledBundleRefresh>,
    tables: Mutex<Vec<(SessionId, Weak<EngineModules>)>>,
    entered: Notify,
    release: Notify,
}
impl ModuleSource for Bindings {
    fn bind<'a>(
        &'a self,
        root: SessionId,
        defaults: &'a Arc<EngineModules>,
    ) -> BoxFuture<'a, Result<Arc<EngineModules>, String>> {
        Box::pin(async move {
            let table = self.refresh.bind(root, defaults).await?;
            let first = {
                let mut tables = self.tables.lock().unwrap();
                tables.push((root, Arc::downgrade(&table)));
                tables.len() == 1
            };
            if first {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(table)
        })
    }
}

async fn scenario(layout: Layout) {
    let f = Fixture::build_without_direct_load().await;
    let path = f._dir.path().join("registry.sqlite3");
    let snapshots = Arc::new(Snapshots {
        registry: test_registry::connect(path.to_str().unwrap())
            .await
            .unwrap(),
        official: AtomicBool::new(false),
    });
    let registry = &snapshots.registry;
    install_host_peer(registry, &agent_only_catalog(), 1).await;
    layout.install(&f, registry, false).await;
    let refresh = Arc::new(
        InstalledBundleRefresh::new(InstalledSource::reader(snapshots.clone()))
            .with_config_file(f._dir.path().join("config.toml"))
            .with_host_runtime(f.host.clone()),
    );
    let runtime = f.engine.runtime_registry();
    refresh.refresh_explicit(&runtime).await.unwrap();
    let source = Arc::new(Bindings {
        refresh: refresh.clone(),
        tables: Mutex::default(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        FakeStep::text_round(
            "done"
        );
        10
    ]));
    let engine = test_engine(&f, provider.clone()).with_module_source(source.clone());
    let root = session(&f, &engine, None).await;
    let child = session(&f, &engine, Some(root)).await;
    let other = session(&f, &engine, None).await;
    assert!(source.tables.lock().unwrap().is_empty());

    let original = layout.config("first");
    write(&f, &original);
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    let run = async |s, text: &str| {
        engine.admit_user_prompt(s, text.into()).await.unwrap();
        let result = engine.run_turn(s, &agent, CancellationToken::new()).await;
        assert!(
            matches!(result, Ok(FinishReason::Stop)),
            "{layout:?} {result:?}"
        );
    };
    let next = layout.config("next") + "[engine.module_policy.retry]\nmax_output_bytes = 2345\n";
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run(root, "root"), run(child, "child"), async {
            source.entered.notified().await;
            while !engine.turn_active(root) || !engine.turn_active(child) {
                tokio::task::yield_now().await;
            }
            assert!(provider.requests().is_empty());
            write(&f, &next);
            source.release.notify_one();
        });
    })
    .await
    .unwrap();
    let pinned = {
        let tables = source.tables.lock().unwrap();
        assert_eq!(tables.len(), 1, "{layout:?}");
        assert_eq!(tables[0].0, root);
        tables[0].1.upgrade().unwrap()
    };
    layout.check(&pinned);
    assert_eq!(
        pinned
            .retry
            .as_ref()
            .unwrap()
            .binding()
            .unwrap()
            .max_output_bytes,
        1024
    );

    let current = || {
        runtime
            .active_snapshot()
            .bind_pure(layout.provider("compaction"), &wire::compaction_decide())
            .unwrap()
    };
    let before = current();
    layout.install(&f, registry, true).await;
    refresh.refresh_explicit(&runtime).await.unwrap();
    assert!(!before.same_instance(&current()));
    drop(before);
    engine.refresh_session_bundles(root).await.unwrap();
    run(root, "more").await;
    run(child, "child again").await;
    assert_eq!(source.tables.lock().unwrap().len(), 1);
    run(other, "other").await;
    run(other, "end").await;
    let recent = {
        let tables = source.tables.lock().unwrap();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[1].0, other);
        tables[1].1.upgrade().unwrap()
    };
    layout.check(&recent);
    assert_eq!(
        recent
            .retry
            .as_ref()
            .unwrap()
            .binding()
            .unwrap()
            .max_output_bytes,
        2345
    );
    for (s, expected) in [(root, "first root"), (other, "next other")] {
        engine.summarize_session(s).await.unwrap();
        let events = engine.replay(s).await.unwrap();
        assert!(events.iter().any(|r|matches!(&r.event,Event::TextDelta{delta,..} if delta.starts_with(COMPACT_CONTEXT_MARKER)&&delta.contains(expected))),"{layout:?} {expected}");
        assert_eq!(
            Projection::from_events(&events),
            engine.read_projection(s).await.unwrap()
        );
    }

    // A reduced grant cancels exactly that scope in both generations.
    write(&f, &next.replace("\"answer_tail\"", "").replace(", ]", "]"));
    refresh.refresh_module_grants().await;
    for table in [&pinned, &recent] {
        assert!(
            table
                .continuation
                .as_ref()
                .unwrap()
                .policy
                .binding()
                .unwrap()
                .revoked
                .is_cancelled()
        );
        assert!(
            !table
                .context
                .as_ref()
                .unwrap()
                .binding()
                .unwrap()
                .revoked
                .is_cancelled()
        );
        assert!(
            !table
                .compaction
                .as_ref()
                .unwrap()
                .binding()
                .unwrap()
                .revoked
                .is_cancelled()
        );
    }
    write(&f, &next);
    let regranted = refresh
        .bind(SessionId::new(), &Arc::default())
        .await
        .unwrap();
    layout.check(&regranted);
    assert!(
        pinned
            .continuation
            .as_ref()
            .unwrap()
            .policy
            .binding()
            .unwrap()
            .revoked
            .is_cancelled()
    );
    let weak = Arc::downgrade(&pinned);
    drop(pinned);
    engine.archive_session(root).await.unwrap();
    assert!(weak.upgrade().is_none());
    engine.unarchive_session(root).await.unwrap();
    run(root, "reopened").await;
    assert_eq!(source.tables.lock().unwrap().len(), 3);

    snapshots.official.store(true, Ordering::Relaxed);
    refresh.refresh_explicit(&runtime).await.unwrap();
    assert!(
        runtime
            .active_snapshot()
            .bundle_catalog()
            .is_official(layout.provider("context"))
    );
    assert!(
        regranted
            .context
            .as_ref()
            .unwrap()
            .binding()
            .unwrap()
            .revoked
            .is_cancelled()
    );
    assert!(
        regranted
            .retry
            .as_ref()
            .unwrap()
            .binding()
            .unwrap()
            .revoked
            .is_cancelled()
    );
    assert!(
        refresh
            .bind(SessionId::new(), &Arc::default())
            .await
            .is_err()
    );
    write(&f, &next.replace("grants.by_id", "grants.official"));
    let official = refresh
        .bind(SessionId::new(), &Arc::default())
        .await
        .unwrap();
    layout.check(&official);
    assert_eq!(provider.requests().len(), 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_use_upgrades_and_revocation() {
    for layout in LAYOUTS {
        scenario(layout).await;
    }
}
