//! Session database schema boundary: initialize fresh stores, reject old formats.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_backend::store::{SessionStore, StoreError};
use hya_native_v3_wire::domain::{Event, SessionId};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

struct TempDb(String);

impl TempDb {
    fn new() -> Self {
        Self(
            std::env::temp_dir()
                .join(format!("hya-schema-{}.db", SessionId::new()))
                .to_string_lossy()
                .into_owned(),
        )
    }

    async fn pool(&self) -> sqlx::SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&self.0)
                    .create_if_missing(true),
            )
            .await
            .unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0));
        }
    }
}

#[tokio::test]
async fn unsupported_and_unknown_schemas_are_rejected_without_migrating() {
    // 1. Pre-v2 19-migration schema is rejected without altering rows or tables.
    {
        let db = TempDb::new();
        let pool = db.pool().await;
        sqlx::raw_sql(
            "CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY, description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL
            );
            CREATE TABLE event_log (seq INTEGER PRIMARY KEY, session_id BLOB, payload TEXT, ts INTEGER);
            INSERT INTO event_log VALUES (1, x'01', 'old transcript', 123);
            CREATE TABLE message (id BLOB PRIMARY KEY);
            INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
            VALUES (1, 'init', 1, x'42367ed799566a115760304b216bba76a27c4a3b293d8a3a84445a7c634b7581716e9ad3c3cb1334e6c3433d2ba04185', 0),
                   (19, 'agent effort preference', 1, x'00', 0);",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let error = SessionStore::connect(&db.0)
            .await
            .err()
            .expect("old database must fail at open");
        assert!(matches!(error, StoreError::UnsupportedDatabase { .. }));
        let msg = error.to_string();
        assert!(msg.contains("unsupported or pre-v2 schema") && msg.contains(&db.0));

        let pool = db.pool().await;
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(versions, vec![1, 19]);
        let payload: String = sqlx::query_scalar("SELECT payload FROM event_log WHERE seq = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(payload, "old transcript");
        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(tables, vec!["_sqlx_migrations", "event_log", "message"]);
        pool.close().await;
    }

    // 2. Table-driven schema rejection cases: unversioned table, v1 resident_actor_claim (rw + ro),
    //    wrong schema_meta format_version, and unknown future migration row.
    enum Setup {
        Raw(&'static str),
        AfterInit(&'static str),
    }
    for (label, setup, check_ro, expect_migrate_err) in [
        (
            "unversioned",
            Setup::Raw("CREATE TABLE session (id BLOB PRIMARY KEY)"),
            false,
            false,
        ),
        (
            "v1-resident-actor-claim",
            Setup::Raw(
                "CREATE TABLE _sqlx_migrations (
                    version BIGINT PRIMARY KEY, description TEXT NOT NULL,
                    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL
                );
                CREATE TABLE event_log (seq INTEGER PRIMARY KEY, session_id BLOB, payload TEXT, ts INTEGER);
                CREATE TABLE resident_actor_claim (
                    actor_id TEXT PRIMARY KEY,
                    root_session_id BLOB NOT NULL,
                    epoch INTEGER NOT NULL,
                    owner_run_id TEXT NOT NULL,
                    state TEXT NOT NULL
                );
                INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                VALUES (1, 'init', 1, x'deadbeef', 0);",
            ),
            true,
            false,
        ),
        (
            "wrong-format-version",
            Setup::AfterInit("UPDATE schema_meta SET value = '1' WHERE key = 'format_version'"),
            false,
            false,
        ),
        (
            "unknown-migration",
            Setup::AfterInit(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                 VALUES (9999, 'unknown schema', 1, x'00', 0)",
            ),
            false,
            true,
        ),
    ] {
        let db = TempDb::new();
        let sql = match setup {
            Setup::Raw(sql) => sql,
            Setup::AfterInit(sql) => {
                drop(SessionStore::connect(&db.0).await.unwrap());
                sql
            }
        };
        let pool = db.pool().await;
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        pool.close().await;

        let err = SessionStore::connect(&db.0)
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} must fail at open"));
        if expect_migrate_err {
            assert!(matches!(err, StoreError::Migrate(_)), "{label}: {err:?}");
        } else {
            assert!(
                matches!(err, StoreError::UnsupportedDatabase { .. }),
                "{label}: {err:?}"
            );
            assert!(err.to_string().contains("unsupported or pre-v2 schema"));
        }
        if check_ro {
            let ro_err = SessionStore::connect_read_only(&db.0)
                .await
                .err()
                .expect("read-only open must also reject v1 database");
            assert!(matches!(ro_err, StoreError::UnsupportedDatabase { .. }));
            assert!(ro_err.to_string().contains("unsupported or pre-v2 schema"));
        }
    }
}

#[tokio::test]
async fn fresh_schema_reopens_and_contains_only_current_tables() {
    let db = TempDb::new();
    let store = SessionStore::connect(&db.0).await.unwrap();
    let session = SessionId::new();
    let event = Event::SessionTitled {
        session,
        title: "persisted".into(),
    };
    store.append_event(session, &event).await.unwrap();
    drop(store);
    let reopened = SessionStore::connect(&db.0).await.unwrap();
    assert_eq!(reopened.replay(session).await.unwrap()[0].event, event);
    drop(reopened);

    let pool = db.pool().await;
    let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name").fetch_all(&pool).await.unwrap();
    assert_eq!(
        tables,
        vec![
            "_sqlx_migrations",
            "agent_effort_preference",
            "agent_model_preference",
            "bundle_claim",
            "bundle_state",
            "event_log",
            "file_blob",
            "model_effort_preference",
            "open_assistant_message",
            "pending_resume",
            "project",
            "project_root",
            "projection_snapshot",
            "saved_permission",
            "schema_meta",
            "session",
            "session_file_change",
            "session_head"
        ]
    );
    let format_version: String =
        sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = 'format_version'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(format_version, "2");
    let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    let claim_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('bundle_claim')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        claim_columns,
        vec![
            "bundle",
            "claim_key",
            "owner",
            "epoch",
            "expires_at",
            "metadata",
            "acquired_at",
            "updated_at",
            "state"
        ]
    );
    let state_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('bundle_state')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        state_columns,
        vec!["bundle", "scope", "key", "value", "version", "updated_at"]
    );
    pool.close().await;
}

#[tokio::test]
async fn session_fence_claims_leave_the_multi_agent_namespace_once() {
    let db = TempDb::new();
    drop(SessionStore::connect(&db.0).await.unwrap());
    // A database from before migration 2, holding a fence and other state.
    let pool = db.pool().await;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 2")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 3")
        .execute(&pool)
        .await
        .unwrap();
    for (bundle, key) in [("hya/multi-agent", "fenced"), ("acme/other", "kept")] {
        sqlx::query(
            "INSERT INTO bundle_claim (bundle, claim_key, owner, epoch, metadata, acquired_at, updated_at, state)
             VALUES (?, ?, 'owner', 3, '{\"root_session_id\":\"r\"}', 0, 0, 'active')",
        )
        .bind(bundle)
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;

    for _ in 0..2 {
        drop(SessionStore::connect(&db.0).await.unwrap());
        let pool = db.pool().await;
        let claims: Vec<(String, String, i64, String)> = sqlx::query_as(
            "SELECT bundle, claim_key, epoch, metadata FROM bundle_claim ORDER BY claim_key",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        // The moved fences name `hya/multi-agent` as their holder.
        assert_eq!(
            claims,
            vec![
                (
                    hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
                    "fenced".into(),
                    3,
                    r#"{"root_session_id":"r","holder":"hya/multi-agent"}"#.into()
                ),
                (
                    "acme/other".into(),
                    "kept".into(),
                    3,
                    r#"{"root_session_id":"r"}"#.into()
                ),
            ]
        );
        pool.close().await;
    }
}

#[tokio::test]
async fn fence_migrations_preserve_non_fence_multi_agent_claims_and_avoid_collisions() {
    let db = TempDb::new();
    drop(SessionStore::connect(&db.0).await.unwrap());
    let pool = db.pool().await;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version IN (2, 3)")
        .execute(&pool)
        .await
        .unwrap();
    // 1. A real fence row under hya/multi-agent (has root_session_id).
    // 2. An unrelated non-fence claim under hya/multi-agent (no root_session_id).
    // 3. A colliding destination row already under hya/session-fence with an explicit holder.
    sqlx::query(
        "INSERT INTO bundle_claim (bundle, claim_key, owner, epoch, metadata, acquired_at, updated_at, state)
         VALUES
           ('hya/multi-agent', 'fence-ok', 'o1', 2, '{\"root_session_id\":\"r1\"}', 0, 0, 'active'),
           ('hya/multi-agent', 'custom-lock', 'o2', 1, '{\"kind\":\"lock\"}', 0, 0, 'active'),
           ('hya/multi-agent', 'colliding', 'o3', 1, '{\"root_session_id\":\"r2\"}', 0, 0, 'active'),
           ('hya/session-fence', 'colliding', 'o4', 5, '{\"root_session_id\":\"r2\",\"holder\":\"acme/other\"}', 0, 0, 'active')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    drop(SessionStore::connect(&db.0).await.unwrap());
    let pool = db.pool().await;
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(
        "SELECT bundle, claim_key, epoch, metadata FROM bundle_claim ORDER BY bundle, claim_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;

    assert_eq!(
        rows,
        vec![
            (
                "hya/multi-agent".into(),
                "colliding".into(),
                1,
                r#"{"root_session_id":"r2"}"#.into(),
            ),
            (
                "hya/multi-agent".into(),
                "custom-lock".into(),
                1,
                r#"{"kind":"lock"}"#.into(),
            ),
            (
                hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
                "colliding".into(),
                5,
                r#"{"root_session_id":"r2","holder":"acme/other"}"#.into(),
            ),
            (
                hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
                "fence-ok".into(),
                2,
                r#"{"root_session_id":"r1","holder":"hya/multi-agent"}"#.into(),
            ),
        ]
    );
}

#[tokio::test]
async fn bundle_state_enforces_injective_scope_key_and_concurrent_version_cas() {
    let store = std::sync::Arc::new(SessionStore::connect_memory().await.unwrap());

    // 1. Injective (bundle, scope, key) separation (no colon-concatenation collision).
    store
        .put_scoped_bundle_state("acme/b", "a", "b:c", br#"{"slot":1}"#, Some(0))
        .await
        .unwrap();
    store
        .put_scoped_bundle_state("acme/b", "a:b", "c", br#"{"slot":2}"#, Some(0))
        .await
        .unwrap();
    store
        .put_scoped_bundle_state("acme/b", "", "a:b:c", br#"{"slot":3}"#, Some(0))
        .await
        .unwrap();

    assert_eq!(
        store
            .get_scoped_bundle_state_entry("acme/b", "a", "b:c")
            .await
            .unwrap()
            .unwrap()
            .value,
        br#"{"slot":1}"#
    );
    assert_eq!(
        store
            .get_scoped_bundle_state_entry("acme/b", "a:b", "c")
            .await
            .unwrap()
            .unwrap()
            .value,
        br#"{"slot":2}"#
    );
    let unscoped = store
        .list_scoped_bundle_state("acme/b", "", None)
        .await
        .unwrap();
    assert_eq!(unscoped.len(), 1);
    assert_eq!(unscoped[0].key, "a:b:c");

    // 2. Concurrent insert-only CAS (expected_version = Some(0)): one wins, one gets conflict.
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for winner_tag in [1u8, 2u8] {
        let store = std::sync::Arc::clone(&store);
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            store
                .put_scoped_bundle_state(
                    "acme/cas",
                    "room",
                    "counter",
                    format!(r#"{{"tag":{winner_tag}}}"#).as_bytes(),
                    Some(0),
                )
                .await
        }));
    }
    let mut wins = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        match handle.await.unwrap() {
            Ok(entry) => {
                assert_eq!(entry.version, 1);
                wins += 1;
            }
            Err(StoreError::BundleStateConflict { .. }) => conflicts += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!((wins, conflicts), (1, 1));

    // 3. Concurrent update CAS (expected_version = Some(1)): one reaches v2, loser conflicts.
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for winner_tag in [10u8, 20u8] {
        let store = std::sync::Arc::clone(&store);
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            store
                .put_scoped_bundle_state(
                    "acme/cas",
                    "room",
                    "counter",
                    format!(r#"{{"tag":{winner_tag}}}"#).as_bytes(),
                    Some(1),
                )
                .await
        }));
    }
    let mut winning_value = None;
    let mut conflicts = 0usize;
    for handle in handles {
        match handle.await.unwrap() {
            Ok(entry) => {
                assert_eq!(entry.version, 2);
                winning_value = Some(entry.value);
            }
            Err(StoreError::BundleStateConflict { .. }) => conflicts += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(conflicts, 1);
    let stored = store
        .get_scoped_bundle_state_entry("acme/cas", "room", "counter")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.version, 2);
    assert_eq!(Some(stored.value), winning_value);
}

/// Existing databases keep validating: the embedded migrator records exactly
/// the `_sqlx_migrations` rows the former `sqlx::migrate!("./migrations")` wrote.
#[tokio::test]
async fn migration_rows_match_the_sqlx_macro_checksums() {
    const MACRO_ROWS: [(i64, &str, &str); 10] = [
        (
            1,
            "init",
            "b10483deee3845e071887b84dc8ee11e50c466e69d35537db550b79111f2e66defd744dfa95bbbbb9b595ea2ba5b9b21",
        ),
        (
            2,
            "session fence claims",
            "3658c32d9157c6855d73d99fd23e21ea0a129f3f71c4b40e841c874348e655f46f15a0f565207853b78d8e4df0b5c9c3",
        ),
        (
            3,
            "session fence holder",
            "28f7e331dc4d279c7a266bfcb6eecfb7ae70dc57d6a08bda0e056e894cedd24baaa8535f71996b2b57bbb60c69e0739e",
        ),
        (
            4,
            "bundle state scope version",
            "403477234e84c21a90b65a302d4076f74daaea80efa37a47c8550878e6c686428437491dc7304fcf7d6c792f2d73d633",
        ),
        (
            5,
            "project changes indexes",
            "37041dbc315a0a0db0ccf25f62e019175086553eb8a87c3d2bf40ff34ba7f764bbbbe48d2c441a37c7eee9ba5666dee7",
        ),
        (
            6,
            "permission grant index",
            "38c31602d8fb741f3421e57681bd601457a48517eaf7e13d0b32fc985799e4a7693e616d17dfc33416eaae13cf4f520a",
        ),
        (
            7,
            "session archive lookup",
            "4ce5bcef088f23a607a0cdc0ffddb242b25920b7fed62cab24bf955e015774a26c8c5c2af0addca930e08f6e48a83e98",
        ),
        (
            8,
            "perf event log indexes",
            "3ebb56f05634d179f4dc328d140260705fbe170464af275f4da984d0deeb2152ce4478a8357bb633daa1fe847893aa71",
        ),
        (
            9,
            "extension event index",
            "ed1c699af4215d6c79944b6f09c1a6388e2828e3a5b8de4b71003481bb7bf0fdb57308d366350cc3eb7d812429135e9c",
        ),
        (
            10,
            "session head",
            "db2bad33a6229b2445eb1f9e065457f560eee7cac4eceeda2edba379b069c8365b3a59572339152a18febcdc1762cdbb",
        ),
    ];
    let db = TempDb::new();
    drop(SessionStore::connect(&db.0).await.unwrap());
    let rows: Vec<(i64, String, Vec<u8>)> = sqlx::query_as(
        "SELECT version, description, checksum FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&db.pool().await)
    .await
    .unwrap();
    let rows: Vec<(i64, &str, String)> = rows
        .iter()
        .map(|(version, description, checksum)| {
            let hex = checksum.iter().map(|b| format!("{b:02x}")).collect();
            (*version, description.as_str(), hex)
        })
        .collect();
    let expected: Vec<(i64, &str, String)> = MACRO_ROWS
        .iter()
        .map(|&(version, description, hex)| (version, description, hex.to_owned()))
        .collect();
    assert_eq!(rows, expected);
}
