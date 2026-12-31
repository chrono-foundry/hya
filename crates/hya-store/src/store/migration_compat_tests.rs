#![allow(clippy::unwrap_used)]
use sqlx::migrate::MigrateError;

use super::migration_compat::*;
use crate::store::{SessionStore, StoreError, embedded_migrator};

#[test]
fn migration_compat_table_matches_store_migrations_one_to_one() {
    assert_eq!(STORE_MIGRATIONS.len(), STORE_MIGRATION_COMPAT.len());
    for (&(m_ver, _, _), &(c_ver, _)) in STORE_MIGRATIONS.iter().zip(STORE_MIGRATION_COMPAT.iter())
    {
        assert_eq!(
            m_ver, c_ver,
            "version mismatch between migrations and compat"
        );
    }
}

#[test]
fn published_handoff_limits_match_the_open_store_api() {
    use hya_version::handoff;
    assert_eq!(
        SessionStore::EVENT_CODEC_VERSION,
        handoff::EVENT_CODEC_VERSION
    );
    assert_eq!(
        SessionStore::compiled_schema_version(),
        handoff::STORE_SCHEMA_VERSION
    );
    assert_eq!(
        SessionStore::pending_migration_compat(handoff::STORE_SCHEMA_VERSION - 1).as_str(),
        handoff::STORE_MIGRATION_CLASS
    );
    assert_eq!(
        SessionStore::min_online_handoff_from_version(),
        handoff::MIN_ONLINE_HANDOFF_FROM_VERSION
    );
}

#[test]
fn pending_migration_compat_classifies_ranges() {
    assert_eq!(
        SessionStore::pending_migration_compat(0),
        MigrationCompat::BreakingRequiresDrain
    );
    assert_eq!(
        SessionStore::pending_migration_compat(3),
        MigrationCompat::BreakingRequiresDrain
    );
    assert_eq!(
        SessionStore::pending_migration_compat(4),
        MigrationCompat::OnlineAdditive
    );
    assert_eq!(
        SessionStore::pending_migration_compat(SessionStore::compiled_schema_version()),
        MigrationCompat::OnlineAdditive
    );
    assert_eq!(SessionStore::min_online_handoff_from_version(), 4);
}

#[tokio::test]
async fn older_binary_tolerates_higher_online_additive_migration() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("additive-rollback.db");
    let db_str = db.to_str().unwrap();

    // Start with the current compiled schema (1..=8).
    let store = SessionStore::connect(db_str).await.unwrap();
    drop(store);

    // Simulate a newer binary applying an OnlineAdditive v99 migration.
    let mut raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
    sqlx::query("CREATE TABLE future_additive_cache (k TEXT PRIMARY KEY, v BLOB NOT NULL)")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
         VALUES (99, 'future additive cache', CURRENT_TIMESTAMP, 1, X'deadbeef', 1)",
    )
    .execute(&raw)
    .await
    .unwrap();
    sqlx::query("INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('migration_compat.99', 'online_additive')")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("PRAGMA user_version = 99")
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;

    // Reopening with this older binary must succeed cleanly without VersionMissing!
    let reopened = SessionStore::connect(db_str).await.unwrap();
    assert_eq!(
        SessionStore::schema_version_read_only(db_str)
            .await
            .unwrap(),
        Some(99)
    );
    drop(reopened);

    // Verify user_version was preserved (not downgraded below 99).
    raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
    let uv: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(uv, 99);
    raw.close().await;
}

#[tokio::test]
async fn older_binary_rejects_higher_breaking_or_unmarked_migration() {
    for (label, meta_val) in [
        ("breaking", Some("breaking_requires_drain")),
        ("unmarked", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("{label}.db"));
        let db_str = db.to_str().unwrap();

        let store = SessionStore::connect(db_str).await.unwrap();
        drop(store);

        let raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
             VALUES (99, 'future breaking', CURRENT_TIMESTAMP, 1, X'deadbeef', 1)",
        )
        .execute(&raw)
        .await
        .unwrap();
        if let Some(v) = meta_val {
            sqlx::query(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('migration_compat.99', ?)",
            )
            .bind(v)
            .execute(&raw)
            .await
            .unwrap();
        }
        sqlx::query("PRAGMA user_version = 99")
            .execute(&raw)
            .await
            .unwrap();
        raw.close().await;

        let err = SessionStore::connect(db_str).await.err().unwrap();
        assert!(
            matches!(
                err,
                StoreError::Migrate(ref m) if matches!(m.downcast_ref::<MigrateError>(), Some(MigrateError::VersionMissing(99)))
            ),
            "{label}: expected VersionMissing(99), got {err:?}"
        );
    }
}

#[tokio::test]
async fn format_version_mismatch_is_rejected_even_with_online_additive_marker() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("format-v3.db");
    let db_str = db.to_str().unwrap();

    let store = SessionStore::connect(db_str).await.unwrap();
    drop(store);

    let raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
    sqlx::query("UPDATE schema_meta SET value = '3' WHERE key = 'format_version'")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
         VALUES (99, 'future format bump', CURRENT_TIMESTAMP, 1, X'deadbeef', 1)",
    )
    .execute(&raw)
    .await
    .unwrap();
    sqlx::query("INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('migration_compat.99', 'online_additive')")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("PRAGMA user_version = 99")
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;

    let err = SessionStore::connect(db_str).await.err().unwrap();
    assert!(
        matches!(err, StoreError::UnsupportedDatabase { .. }),
        "expected UnsupportedDatabase on format_version=3, got {err:?}"
    );
}

#[tokio::test]
async fn connect_runtime_handoff_defers_migration_until_run_pending_migrations() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("deferred-handoff.db");
    let db_str = db.to_str().unwrap();

    // Seed a v5 database (migrations 1..=5 only; 6..=8 are pending OnlineAdditive).
    {
        use sqlx::Connection as _;
        let mut conn = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        embedded_migrator(&STORE_MIGRATIONS[..5])
            .await
            .unwrap()
            .run(&mut conn)
            .await
            .unwrap();
    }
    assert_eq!(
        SessionStore::schema_version_read_only(db_str)
            .await
            .unwrap(),
        Some(5)
    );

    // Opening via connect_runtime_handoff must NOT apply migrations 6..=8 yet!
    let handoff_store = SessionStore::connect_runtime_handoff(db_str).await.unwrap();
    assert_eq!(
        SessionStore::schema_version_read_only(db_str)
            .await
            .unwrap(),
        Some(5),
        "connect_runtime_handoff must defer migrations until run_pending_migrations()"
    );

    // Explicit run_pending_migrations() advances schema to compiled_schema_version().
    handoff_store.run_pending_migrations().await.unwrap();
    assert_eq!(
        SessionStore::schema_version_read_only(db_str)
            .await
            .unwrap(),
        Some(SessionStore::compiled_schema_version())
    );
    drop(handoff_store);
}

/// Everything a database says about its schema, except when each migration ran.
async fn schema(conn: &mut sqlx::SqliteConnection) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for sql in [
        "SELECT type || '|' || name || '|' || tbl_name || '|' || coalesce(sql, '') FROM sqlite_schema ORDER BY type, name",
        "SELECT version || '|' || description || '|' || success || '|' || hex(checksum) FROM _sqlx_migrations ORDER BY version",
        "SELECT key || '|' || value FROM schema_meta ORDER BY key",
        "SELECT CAST(user_version AS TEXT) FROM pragma_user_version",
    ] {
        rows.extend(
            sqlx::query_scalar::<_, String>(sql)
                .fetch_all(&mut *conn)
                .await
                .unwrap(),
        );
    }
    rows
}

#[tokio::test]
async fn a_fresh_database_is_the_same_as_one_that_sqlx_migrated() {
    use sqlx::Connection as _;

    let mut migrator = embedded_migrator(STORE_MIGRATIONS).await.unwrap();
    let mut fresh = sqlx::SqliteConnection::connect(":memory:").await.unwrap();
    run_migrations_with_compat(&mut fresh, &mut migrator, STORE_MIGRATION_COMPAT)
        .await
        .unwrap();

    let mut migrated = sqlx::SqliteConnection::connect(":memory:").await.unwrap();
    migrator.run_direct(&mut migrated).await.unwrap();
    record_migration_compat_metadata(&mut migrated, STORE_MIGRATION_COMPAT)
        .await
        .unwrap();
    let version = SessionStore::compiled_schema_version();
    sqlx::raw_sql(&std::fmt::format(format_args!(
        "PRAGMA user_version = {version}"
    )))
    .execute(&mut migrated)
    .await
    .unwrap();
    let expected = schema(&mut migrated).await;
    assert!(expected.len() > STORE_MIGRATIONS.len());
    assert_eq!(schema(&mut fresh).await, expected);

    // SQLx accepts the result as its own and has nothing left to do.
    migrator.run_direct(&mut fresh).await.unwrap();
    assert_eq!(schema(&mut fresh).await, expected);
}

#[tokio::test]
async fn a_failed_fresh_schema_leaves_the_database_empty() {
    use sqlx::Connection as _;

    let broken: hya_sqlite_migrations::EmbeddedMigrations = &[
        (
            1,
            "it's fine",
            "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT)",
        ),
        (2, "broken", "CREATE TABLE schema_meta (key TEXT)"),
    ];
    let mut migrator = embedded_migrator(broken).await.unwrap();
    let mut conn = sqlx::SqliteConnection::connect(":memory:").await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    let result = run_migrations_with_compat(&mut tx, &mut migrator, &[]).await;
    assert!(matches!(result, Err(StoreError::Sqlite(_))), "{result:?}");
    tx.rollback().await.unwrap();
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_schema")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(tables, 0);
}

/// A migration that reads the whole log takes longer than any open timeout on
/// a large enough store, and a rollback would repeat on every later start.
/// A database that waits for migration 9, which indexes these `rows` events.
async fn schema_8_store(path: &std::path::Path, rows: u32) {
    use sqlx::Connection as _;
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let mut conn = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    embedded_migrator(&STORE_MIGRATIONS[..8])
        .await
        .unwrap()
        .run(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
         INSERT INTO event_log (session_id, ts, payload) \
         SELECT x'01', i, '{\"type\":\"extension\",\"bundle\":\"b' || i || '\",\"kind\":\"k\"}' FROM n",
    )
    .bind(rows)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
}

#[tokio::test]
async fn open_timeout_does_not_stop_a_pending_migration() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("large.db");
    let db_str = db.to_str().unwrap();
    schema_8_store(&db, 300_000).await;

    let limit = std::time::Duration::from_millis(100);
    let started = std::time::Instant::now();
    let store = SessionStore::connect_runtime_bounded(db_str, limit, limit, limit).await;
    assert!(
        started.elapsed() > limit,
        "the migration must outlast the limit for this test to mean anything"
    );
    drop(store.map_err(|(error, _)| error).unwrap());
    assert_eq!(
        SessionStore::schema_version_read_only(db_str)
            .await
            .unwrap(),
        Some(SessionStore::compiled_schema_version())
    );
}

async fn connect_capped(db: &std::path::Path, handoff: bool) -> SessionStore {
    let limit = std::time::Duration::from_secs(2);
    SessionStore::connect_file_inner(
        crate::store::database_paths(db.to_str().unwrap())
            .unwrap()
            .unwrap(),
        None,
        false,
        handoff,
        limit,
        limit,
        Default::default(),
        crate::store::wal::TEST_CEILING,
        Default::default(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_migration_may_write_more_than_the_wal_ceiling() {
    use crate::store::wal::{TEST_CEILING, wal_bytes};
    use sqlx::Connection as _;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("large.db");
    schema_8_store(&db, 40_000).await;
    // A reader of another process pins the WAL, and must not hold up the open.
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&db);
    let mut reader = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::raw_sql("BEGIN; SELECT 1 FROM event_log LIMIT 1")
        .execute(&mut reader)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let store = connect_capped(&db, false).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    assert!(wal_bytes(&db).unwrap() > TEST_CEILING);
    reader.close().await.unwrap();
    let session = hya_domain::domain::SessionId::new();
    let created = crate::events::project_session(session, None, "build", "fake", "/tmp");
    store.append_event(session, &created).await.unwrap();
    assert!(
        wal_bytes(&db).unwrap() < TEST_CEILING,
        "the ceiling holds again"
    );
}

#[tokio::test]
async fn a_handoff_refuses_a_migration_over_the_wal_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("large.db");
    let version = || async {
        SessionStore::schema_version_read_only(db.to_str().unwrap())
            .await
            .unwrap()
    };
    schema_8_store(&db, 40_000).await;
    let store = connect_capped(&db, true).await;
    store.run_pending_migrations().await.unwrap_err();
    assert_eq!(version().await, Some(8), "rolled back");
    drop(store);
    drop(connect_capped(&db, false).await);
    assert_eq!(
        version().await,
        Some(SessionStore::compiled_schema_version())
    );
}
