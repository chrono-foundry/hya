use super::*;
use crate::engine::hya_bus::{Error, Spec};
use crate::engine::runtime_registry::BoundStream;
use hya_bus_host::load::engine_stream::BATCH;
use hya_bus_host::load::process_bus::STATUS_INTERNAL;

fn exact() -> Spec {
    Spec {
        namespace: "engine.test".into(),
        operation: "records".into(),
        major: 1,
        revision: 1,
        schema_sha256: [7; 32],
    }
}

async fn duplex(f: &Fixture, binding: &BoundStream, bytes: usize, seed: u8) -> Result<(), Error> {
    let cancel = CancellationToken::new();
    let mut stream = binding.open(f.root, &cancel, bytes).await?;
    let cap = stream.writer.record_bytes();
    assert!(cap <= 65536);
    let n = bytes.div_ceil(cap);
    let len = |i: usize| cap.min(bytes - i * cap);
    let marker = |i: usize| (i as u8).wrapping_add(seed);
    let upload = async {
        for start in (0..n).step_by(BATCH) {
            let frames = (start..(start + BATCH).min(n)).map(|i| vec![marker(i); len(i)]);
            stream.writer.send(frames).await?;
        }
        stream.writer.end().await
    };
    tokio::pin!(upload);
    // A non-reading host fills both directions. Continue polling the same
    // writer after the receiver starts returning credit.
    if bytes > 16 << 20 {
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut upload)
                .await
                .is_err()
        );
    }
    let download = async {
        for i in 0..n {
            let data = stream.reader.recv().await?.ok_or(Error::BadReply)?;
            assert_eq!(data.len(), len(i));
            assert!(data.iter().all(|&b| b == marker(i)));
        }
        assert_eq!(stream.reader.recv().await?, None);
        assert_eq!(stream.reader.remaining(), 0);
        Ok(())
    };
    tokio::try_join!(upload, download)?;
    Ok(())
}

async fn records(f: &Fixture, id: &str) -> anyhow::Result<()> {
    let runtime = f.engine.runtime_registry();
    let publication = runtime.active_snapshot();
    let mut wrong = exact();
    wrong.schema_sha256[0] ^= 1;
    assert_eq!(
        publication.bind_pure_stream(id, &wrong).err(),
        Some(Error::Incompatible)
    );
    if id == NATIVE {
        let wrong_echo = Spec {
            operation: "bad_echo".into(),
            ..exact()
        };
        let stream = publication.bind_pure_stream(id, &wrong_echo)?;
        assert_eq!(
            stream
                .open(f.root, &CancellationToken::new(), 64)
                .await
                .err(),
            Some(Error::BadReply)
        );
    }
    let retry = crate::app::engine_modules::wire::retry_decide();
    assert_eq!(
        publication.bind_pure_stream(id, &retry).err(),
        Some(Error::Unsupported)
    );
    let binding = publication.bind_pure_stream(id, &exact())?;
    drop(publication);
    let _work = f.engine.admit_session_scope_work(f.root).await?;
    framed(f, &binding).await?;
    tokio::try_join!(
        duplex(f, &binding, (20 << 20) + 17, 7),
        duplex(f, &binding, (3 << 20) + 51, 29)
    )?;

    let cancel = CancellationToken::new();
    for (request, result) in [("wrong-seq", Err(Error::BadReply)), ("early", Ok(None))] {
        let mut stream = binding.open(f.root, &cancel, 64).await?;
        stream
            .writer
            .send(std::iter::once(request.as_bytes().to_vec()))
            .await?;
        assert_eq!(stream.reader.recv().await, result);
    }
    let policy: crate::app::config::ModulePolicy =
        toml::from_str("max_output_bytes=7\non_failure='builtin'")?;
    let limits = policy.binding(id, cancel.clone(), 8 << 20);
    let mut stream = binding
        .open(f.root, &limits.revoked, limits.max_output_bytes)
        .await?;
    stream
        .writer
        .send([vec![1; 4], vec![2; 4]].into_iter())
        .await?;
    assert_eq!(stream.reader.recv().await?, Some(vec![1; 4]));
    assert_eq!(stream.reader.recv().await, Err(Error::Limit));
    drop(stream);

    let mut stream = binding.open(f.root, &cancel, 64).await?;
    let (reply, ()) = tokio::join!(stream.reader.recv(), async {
        tokio::task::yield_now().await;
        cancel.cancel();
    });
    assert_eq!(reply, Err(Error::Cancelled));
    assert_eq!(stream.writer.end().await, Err(Error::Cancelled));
    drop(stream);
    duplex(f, &binding, 17, 101).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn native_lossless_records() -> anyhow::Result<()> {
    let f = Fixture::build_without_direct_load().await;
    let (_refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    records(&f, NATIVE).await
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn js_lossless_records() -> anyhow::Result<()> {
    let f = Fixture::build_without_direct_load().await;
    let (_refresh, _) = install(&f, &process(&f, "pure")).await;
    records(&f, PROCESS).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn pinned_native_streams_survive_provider_rotation_and_release_the_old_generation()
-> anyhow::Result<()> {
    let f = Fixture::build_without_direct_load().await;
    let catalog = prepare("engine", "apis, services");
    let (refresh, registry) = install(&f, &catalog).await;
    let resolver = BundleConfigResolver::new(refresh.config_file().to_path_buf(), BTreeMap::new());
    let bundle = &catalog.bundles()[0];
    let config = BundleRuntimeConfig::capture(bundle, None, resolver.location(NATIVE)?);
    let key = (NATIVE.to_owned(), config.fingerprint(bundle, false)?, false);
    let original = Arc::downgrade(
        &refresh
            .source_cache()
            .get(&key)
            .unwrap()
            .bundle
            .native
            .unwrap(),
    );
    let runtime = f.engine.runtime_registry();
    let publication = runtime.active_snapshot();
    let binding = publication.bind_pure_stream(NATIVE, &exact())?;
    let token = CancellationToken::new();
    let mut active = binding.open(f.root, &token, 300).await?;
    active
        .writer
        .send(std::iter::once(b"first".to_vec()))
        .await?;
    registry.uninstall(NATIVE).await?;
    install_host_peer(
        &registry,
        &prepare_revision("engine", "apis, services", "_live"),
        3,
    )
    .await;
    refresh.refresh_explicit(&runtime).await?;
    assert!(publication.bind_pure_stream(NATIVE, &exact()).is_err());
    drop(publication);
    let new = runtime
        .active_snapshot()
        .bind_pure_stream(NATIVE, &exact())?;
    active
        .writer
        .send(std::iter::once(b"second".to_vec()))
        .await?;
    active.writer.end().await?;
    assert_eq!(active.reader.recv().await?, Some(b"first".to_vec()));
    assert_eq!(active.reader.recv().await?, Some(b"second".to_vec()));
    assert_eq!(active.reader.recv().await?, None);
    drop(active);
    tokio::try_join!(duplex(&f, &binding, 17, 13), duplex(&f, &new, 23, 37))?;
    assert!(original.upgrade().is_some());
    drop(binding);
    tokio::time::timeout(Duration::from_secs(5), async {
        while original.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn process_rotation_keeps_each_connection_and_its_negotiated_byte_window()
-> anyhow::Result<()> {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, registry) = install(&f, &process_with_window(&f, "pure", 4096)).await;
    let runtime = f.engine.runtime_registry();
    let pinned = runtime
        .active_snapshot()
        .bind_pure_stream(PROCESS, &exact())?;
    let cancel = CancellationToken::new();
    let mut active = pinned.open(f.root, &cancel, 32).await?;
    assert_eq!(active.writer.record_bytes(), 4096);
    registry.uninstall(PROCESS).await?;
    install_host_peer(&registry, &process(&f, "pure"), 3).await;
    refresh.refresh_explicit(&runtime).await?;
    let new = runtime
        .active_snapshot()
        .bind_pure_stream(PROCESS, &exact())?;
    active
        .writer
        .send(std::iter::once(b"pinned".to_vec()))
        .await?;
    active.writer.end().await?;
    assert_eq!(active.reader.recv().await?, Some(b"pinned".to_vec()));
    assert_eq!(active.reader.recv().await?, None);
    drop(active);
    for (binding, size) in [(&pinned, 4096), (&new, 65536)] {
        let stream = binding.open(f.root, &cancel, 32).await?;
        assert_eq!(stream.writer.record_bytes(), size);
        drop(stream);
        duplex(&f, binding, 65537, 239).await?;
    }
    Ok(())
}

async fn framed(f: &Fixture, binding: &BoundStream) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use hya_bus_host::load::engine_stream::items::Items;

    let token = CancellationToken::new();
    let body = "𐐷语言".repeat(1_700_003);
    let raw = binding.open(f.root, &token, body.len() + 66_000).await?;
    let cap = raw.writer.record_bytes();
    let padding = vec![7; cap - 10 - 5 - 5 - 2];
    let mut exchange = Items::new(raw);
    exchange.bytes(254, b"frame").await?;
    exchange.encode(1, 0, |_| {}).await?;
    exchange.bytes(2, &padding).await?;
    // The first byte of this length fits the first record. The remaining
    // three and the middle of a UTF-8 sequence land in later records.
    exchange.bytes(3, body.as_bytes()).await?;
    exchange.bytes(255, &[]).await?;
    exchange.flush().await?;
    assert_eq!(exchange.read().await?, (254, b"frame".as_slice()));
    assert_eq!(exchange.read().await?, (1, [].as_slice()));
    assert_eq!(exchange.read().await?, (2, padding.as_slice()));
    assert_eq!(exchange.read().await?, (3, body.as_bytes()));
    assert_eq!(exchange.read().await?, (255, [].as_slice()));
    exchange.finish().await?;

    for (invalid, error) in [
        (vec![1, 255, 255, 255, 255], Error::Limit),
        (vec![], Error::Provider(STATUS_INTERNAL)),
        (vec![1, 0], Error::BadReply),
        (vec![1, 5, 0, 0, 0, 3], Error::BadReply),
        (vec![0, 0, 0, 0, 0], Error::BadReply),
    ] {
        let mut raw = binding.open(f.root, &token, 64).await?;
        if !invalid.is_empty() {
            raw.writer.send(std::iter::once(invalid)).await?;
        }
        raw.writer.end().await?;
        assert_eq!(Items::new(raw).read().await, Err(error));
    }

    // A peer that leaves before the host sends more input has failed too.
    let mut raw = binding.open(f.root, &token, 64).await?;
    raw.writer.end().await?;
    let mut io = Items::new(raw);
    let error = loop {
        if let Err(error) = io.resume_upload() {
            break error;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(error, Error::Provider(STATUS_INTERNAL));
    let raw = binding.open(f.root, &token, 64).await?;
    let mut exchange = Items::new(raw);
    exchange.bytes(1, b"one").await?;
    exchange.bytes(2, b"two").await?;
    exchange.flush().await?;
    assert_eq!(exchange.read().await?, (1, b"one".as_slice()));
    assert_eq!(exchange.finish().await, Err(Error::BadReply));

    // A reply can overtake the host's own confirmation of the last write.
    let mut exchange = Items::new(binding.open(f.root, &token, 1 << 20).await?);
    for turn in 0..2_000_u32 {
        exchange.resume_upload()?;
        exchange.bytes(1, &turn.to_le_bytes()).await?;
        exchange
            .flush()
            .await
            .with_context(|| format!("round trip {turn}"))?;
        assert_eq!(exchange.read().await?, (1, turn.to_le_bytes().as_slice()));
    }
    exchange.finish().await?;
    Ok(())
}
