//! Generic bundle-scoped key/value state storage (`bundle_state`).

use hya_native_v3_wire::domain::now_millis;
use sqlx::Row;

use crate::durable_write::MutationKind;
use crate::{SessionStore, StoreError, StoreTransaction};

/// One row stored in `bundle_state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleStateEntry {
    /// Owning bundle identifier.
    pub bundle: String,
    /// Logical scope within the bundle (empty string for unscoped legacy keys).
    pub scope: String,
    /// Key within `(bundle, scope)`.
    pub key: String,
    /// Raw stored bytes.
    pub value: Vec<u8>,
    /// Monotonic optimistic-concurrency version counter (`>= 1`).
    pub version: u64,
    /// Unix epoch milliseconds when the entry was last written.
    pub updated_at: i64,
}

fn validate_bundle_and_key(bundle: &str, key: &str) -> Result<(), StoreError> {
    if bundle.trim().is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle identifier must not be empty".to_string(),
        ));
    }
    if key.is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle_state key must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn validate_bundle(bundle: &str) -> Result<(), StoreError> {
    if bundle.trim().is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle identifier must not be empty".to_string(),
        ));
    }
    Ok(())
}

impl SessionStore {
    /// Read the raw value for `(bundle, "", key)`, or `None` if absent.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn get_bundle_state(
        &self,
        bundle: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        let bundle = bundle.to_owned();
        let key = key.to_owned();
        self.run_read_bounded("get_bundle_state", async |conn| {
            let value = sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT value FROM bundle_state WHERE bundle = ? AND scope = '' AND key = ?",
            )
            .bind(bundle)
            .bind(key)
            .fetch_optional(conn)
            .await?;
            Ok(value)
        })
        .await
    }

    /// Read the full [`BundleStateEntry`] for `(bundle, "", key)`.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn get_bundle_state_entry(
        &self,
        bundle: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, StoreError> {
        self.get_scoped_bundle_state_entry(bundle, "", key).await
    }

    /// Read the full [`BundleStateEntry`] (including `scope`, `version`, and
    /// `updated_at`) for injective `(bundle, scope, key)`.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn get_scoped_bundle_state_entry(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        let bundle_owned = bundle.to_owned();
        let scope_owned = scope.to_owned();
        let key_owned = key.to_owned();
        self.run_read_bounded("get_scoped_bundle_state_entry", async |conn| {
            let row = sqlx::query(
                "SELECT bundle, scope, key, value, version, updated_at \
                 FROM bundle_state WHERE bundle = ? AND scope = ? AND key = ?",
            )
            .bind(bundle_owned)
            .bind(scope_owned)
            .bind(key_owned)
            .fetch_optional(conn)
            .await?;
            row.map(decode_entry).transpose()
        })
        .await
    }

    /// Read and JSON-decode the value for `(bundle, "", key)`.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`], [`StoreError::Json`], or SQLite errors.
    pub async fn get_bundle_state_json(
        &self,
        bundle: &str,
        key: &str,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        let Some(bytes) = self.get_bundle_state(bundle, key).await? else {
            return Ok(None);
        };
        let value = serde_json::from_slice(&bytes)?;
        Ok(Some(value))
    }

    /// Upsert a raw byte value for `(bundle, "", key)` inside a `BEGIN IMMEDIATE` transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn set_bundle_state(
        &self,
        bundle: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), StoreError> {
        self.mutate(
            MutationKind::BundleState,
            bundle.len() + key.len() + value.len(),
            (bundle.to_owned(), key.to_owned(), value.to_vec()),
            |(bundle, key, value), conn| {
                Box::pin(Self::set_bundle_state_on(conn, bundle, key, value))
            },
        )
        .await
    }

    /// JSON-encode and upsert a value for `(bundle, "", key)` inside a `BEGIN IMMEDIATE` transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`], [`StoreError::Json`], or SQLite errors.
    pub async fn set_bundle_state_json(
        &self,
        bundle: &str,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec(value)?;
        self.set_bundle_state(bundle, key, &bytes).await
    }

    /// Write `(bundle, scope, key)` atomically with optional optimistic-concurrency
    /// `expected_version` CAS, returning the persisted entry with its new monotonic
    /// `version`.
    ///
    /// - `expected_version == None`: unconditional upsert (inserts at version `1`,
    ///   or increments existing `version` by `1`).
    /// - `expected_version == Some(0)`: insert-only; fails with
    ///   [`StoreError::BundleStateConflict`] if the row already exists.
    /// - `expected_version == Some(v)` (`v >= 1`): conditional update; succeeds only
    ///   when the row exists with `version == v` and increments it to `v + 1`, else
    ///   fails with [`StoreError::BundleStateConflict`].
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateConflict`] on CAS mismatch,
    /// [`StoreError::BundleStateData`] for invalid inputs, or SQLite errors.
    pub async fn put_scoped_bundle_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: &[u8],
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        self.mutate(
            MutationKind::BundleState,
            bundle.len() + scope.len() + key.len() + value.len(),
            (
                bundle.to_owned(),
                scope.to_owned(),
                key.to_owned(),
                value.to_vec(),
            ),
            move |(bundle, scope, key, value), conn| {
                Box::pin(async move {
                    let now = now_millis();
                    let row = match expected_version {
            None => {
                sqlx::query(
                    "INSERT INTO bundle_state (bundle, scope, key, value, version, updated_at) \
                     VALUES (?, ?, ?, ?, 1, ?) \
                     ON CONFLICT(bundle, scope, key) DO UPDATE SET \
                         value = excluded.value, \
                         version = bundle_state.version + 1, \
                         updated_at = excluded.updated_at \
                     RETURNING bundle, scope, key, value, version, updated_at",
                )
                .bind(bundle)
                .bind(scope)
                .bind(key)
                .bind(value)
                .bind(now)
                .fetch_optional(conn)
                .await?
            }
            Some(0) => {
                sqlx::query(
                    "INSERT OR IGNORE INTO bundle_state \
                     (bundle, scope, key, value, version, updated_at) \
                     VALUES (?, ?, ?, ?, 1, ?) \
                     RETURNING bundle, scope, key, value, version, updated_at",
                )
                .bind(bundle)
                .bind(scope)
                .bind(key)
                .bind(value)
                .bind(now)
                .fetch_optional(conn)
                .await?
            }
            Some(expected) => {
                let expected_i64 = i64::try_from(expected).map_err(|_| {
                    StoreError::BundleStateData(
                        "expected_version exceeds SQLite INTEGER range".to_string(),
                    )
                })?;
                sqlx::query(
                    "UPDATE bundle_state \
                     SET value = ?, version = version + 1, updated_at = ? \
                     WHERE bundle = ? AND scope = ? AND key = ? AND version = ? \
                     RETURNING bundle, scope, key, value, version, updated_at",
                )
                .bind(value)
                .bind(now)
                .bind(bundle)
                .bind(scope)
                .bind(key)
                .bind(expected_i64)
                .fetch_optional(conn)
                .await?
            }
        };
                    let Some(row) = row else {
                        return Err(StoreError::BundleStateConflict {
                            bundle: bundle.clone(),
                            scope: scope.clone(),
                            key: key.clone(),
                        });
                    };
                    decode_entry(row)
                })
            },
        )
        .await
    }

    /// Atomically compare-and-set `(bundle, "", key)` by raw byte payload inside a
    /// `BEGIN IMMEDIATE` transaction.
    ///
    /// - `expected == None`: succeeds only if the key is currently absent.
    /// - `expected == Some(prev)`: succeeds only if the key exists and equals `prev`.
    /// - `new_value == None`: deletes the key on match; `Some(next)` upserts `next`.
    ///
    /// Returns `true` when the transition was applied, `false` when the expected state did not match.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn compare_and_set_bundle_state(
        &self,
        bundle: &str,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<bool, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        self.mutate(
            MutationKind::BundleState,
            bundle.len()
                + key.len()
                + expected.map_or(0, <[u8]>::len)
                + new_value.map_or(0, <[u8]>::len),
            (
                bundle.to_owned(),
                key.to_owned(),
                expected.map(<[u8]>::to_vec),
                new_value.map(<[u8]>::to_vec),
            ),
            move |(bundle, key, expected, new_value), conn| {
                Box::pin(async move {
                    let now = now_millis();
                    let transitioned = match (expected.as_deref(), new_value.as_deref()) {
                        (None, None) => {
                            let exists: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM bundle_state WHERE bundle = ? AND scope = '' AND key = ?",
                )
                .bind(bundle)
                .bind(key)
                .fetch_optional(conn)
                .await?;
                            exists.is_none()
                        }
                        (None, Some(next)) => {
                            let res = sqlx::query(
                                "INSERT OR IGNORE INTO bundle_state \
                     (bundle, scope, key, value, version, updated_at) \
                     VALUES (?, '', ?, ?, 1, ?)",
                            )
                            .bind(bundle)
                            .bind(key)
                            .bind(next)
                            .bind(now)
                            .execute(conn)
                            .await?;
                            res.rows_affected() == 1
                        }
                        (Some(prev), None) => {
                            let res = sqlx::query(
                                "DELETE FROM bundle_state \
                     WHERE bundle = ? AND scope = '' AND key = ? AND value = ?",
                            )
                            .bind(bundle)
                            .bind(key)
                            .bind(prev)
                            .execute(conn)
                            .await?;
                            res.rows_affected() == 1
                        }
                        (Some(prev), Some(next)) => {
                            let res = sqlx::query(
                    "UPDATE bundle_state SET value = ?, version = version + 1, updated_at = ? \
                     WHERE bundle = ? AND scope = '' AND key = ? AND value = ?",
                )
                .bind(next)
                .bind(now)
                .bind(bundle)
                .bind(key)
                .bind(prev)
                .execute(conn)
                .await?;
                            res.rows_affected() == 1
                        }
                    };
                    Ok(transitioned)
                })
            },
        )
        .await
    }

    /// Delete `(bundle, "", key)`. Returns `true` if a row existed.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn delete_bundle_state(&self, bundle: &str, key: &str) -> Result<bool, StoreError> {
        self.delete_scoped_bundle_state(bundle, "", key).await
    }

    /// Delete injective `(bundle, scope, key)`. Returns `true` if a row existed.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn delete_scoped_bundle_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<bool, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        self.mutate(
            MutationKind::BundleState,
            bundle.len() + scope.len() + key.len(),
            (bundle.to_owned(), scope.to_owned(), key.to_owned()),
            move |(bundle, scope, key), conn| {
                Box::pin(async move {
                    let res = sqlx::query(
                        "DELETE FROM bundle_state WHERE bundle = ? AND scope = ? AND key = ?",
                    )
                    .bind(bundle)
                    .bind(scope)
                    .bind(key)
                    .execute(conn)
                    .await?;
                    Ok(res.rows_affected() > 0)
                })
            },
        )
        .await
    }

    /// Delete all unscoped entries for `bundle` whose keys start with `prefix`
    /// (or all unscoped entries for `bundle` if `prefix` is empty). Returns the
    /// count of deleted rows.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn delete_bundle_state_prefix(
        &self,
        bundle: &str,
        prefix: &str,
    ) -> Result<u64, StoreError> {
        validate_bundle(bundle)?;
        self.mutate(
            MutationKind::BundleState,
            bundle.len() + prefix.len(),
            (bundle.to_owned(), prefix.to_owned()),
            move |(bundle, prefix), conn| {
                Box::pin(async move {
                    let res = if prefix.is_empty() {
                        sqlx::query("DELETE FROM bundle_state WHERE bundle = ? AND scope = ''")
                            .bind(bundle)
                            .execute(conn)
                            .await?
                    } else {
                        sqlx::query(
                "DELETE FROM bundle_state WHERE bundle = ? AND scope = '' AND instr(key, ?) = 1",
            )
            .bind(bundle)
            .bind(prefix)
            .execute(conn)
            .await?
                    };
                    Ok(res.rows_affected())
                })
            },
        )
        .await
    }

    /// List unscoped keys for `bundle` matching optional `prefix`, sorted lexicographically.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn list_bundle_state_keys(
        &self,
        bundle: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        validate_bundle(bundle)?;
        let bundle = bundle.to_owned();
        let prefix = prefix.filter(|p| !p.is_empty()).map(str::to_owned);
        self.run_read_bounded("list_bundle_state_keys", async |conn| {
            let keys = match prefix {
                Some(prefix) => {
                    sqlx::query_scalar::<_, String>(
                        "SELECT key FROM bundle_state \
                         WHERE bundle = ? AND scope = '' AND instr(key, ?) = 1 ORDER BY key",
                    )
                    .bind(bundle)
                    .bind(prefix)
                    .fetch_all(conn)
                    .await?
                }
                None => {
                    sqlx::query_scalar::<_, String>(
                        "SELECT key FROM bundle_state \
                         WHERE bundle = ? AND scope = '' ORDER BY key",
                    )
                    .bind(bundle)
                    .fetch_all(conn)
                    .await?
                }
            };
            Ok(keys)
        })
        .await
    }

    /// List unscoped entries for `bundle` matching optional `prefix`, sorted by key.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn list_bundle_state(
        &self,
        bundle: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, StoreError> {
        self.list_scoped_bundle_state(bundle, "", prefix).await
    }

    /// List entries under injective `(bundle, scope)` matching optional `prefix`,
    /// sorted by key.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn list_scoped_bundle_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, StoreError> {
        validate_bundle(bundle)?;
        let bundle = bundle.to_owned();
        let scope = scope.to_owned();
        let prefix = prefix.filter(|p| !p.is_empty()).map(str::to_owned);
        self.run_read_bounded("list_scoped_bundle_state", async |conn| {
            let rows =
                match prefix {
                    Some(prefix) => sqlx::query(
                        "SELECT bundle, scope, key, value, version, updated_at FROM bundle_state \
                         WHERE bundle = ? AND scope = ? AND instr(key, ?) = 1 ORDER BY key",
                    )
                    .bind(bundle)
                    .bind(scope)
                    .bind(prefix)
                    .fetch_all(conn)
                    .await?,
                    None => sqlx::query(
                        "SELECT bundle, scope, key, value, version, updated_at FROM bundle_state \
                         WHERE bundle = ? AND scope = ? ORDER BY key",
                    )
                    .bind(bundle)
                    .bind(scope)
                    .fetch_all(conn)
                    .await?,
                };
            rows.into_iter().map(decode_entry).collect()
        })
        .await
    }

    /// Read `(bundle, "", key)` inside an open [`StoreTransaction`].
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn get_bundle_state_in_tx(
        tx: &mut StoreTransaction<'_>,
        bundle: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        let value = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT value FROM bundle_state WHERE bundle = ? AND scope = '' AND key = ?",
        )
        .bind(bundle)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(value)
    }

    /// Upsert `(bundle, "", key)` inside an open [`StoreTransaction`].
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn set_bundle_state_in_tx(
        tx: &mut StoreTransaction<'_>,
        bundle: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), StoreError> {
        Self::set_bundle_state_on(tx, bundle, key, value).await
    }

    async fn set_bundle_state_on(
        conn: &mut sqlx::SqliteConnection,
        bundle: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), StoreError> {
        validate_bundle_and_key(bundle, key)?;
        sqlx::query(
            "INSERT INTO bundle_state (bundle, scope, key, value, version, updated_at) \
             VALUES (?, '', ?, ?, 1, ?) \
             ON CONFLICT(bundle, scope, key) DO UPDATE SET \
                 value = excluded.value, \
                 version = bundle_state.version + 1, \
                 updated_at = excluded.updated_at",
        )
        .bind(bundle)
        .bind(key)
        .bind(value)
        .bind(now_millis())
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Delete `(bundle, "", key)` inside an open [`StoreTransaction`]. Returns `true` if a row existed.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn delete_bundle_state_in_tx(
        tx: &mut StoreTransaction<'_>,
        bundle: &str,
        key: &str,
    ) -> Result<bool, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        let res =
            sqlx::query("DELETE FROM bundle_state WHERE bundle = ? AND scope = '' AND key = ?")
                .bind(bundle)
                .bind(key)
                .execute(&mut **tx)
                .await?;
        Ok(res.rows_affected() > 0)
    }
}

fn decode_entry(row: sqlx::sqlite::SqliteRow) -> Result<BundleStateEntry, StoreError> {
    let version_raw: i64 = row.try_get("version")?;
    let version = u64::try_from(version_raw)
        .ok()
        .filter(|v| *v >= 1)
        .ok_or_else(|| StoreError::BundleStateData("invalid bundle_state version".to_string()))?;
    Ok(BundleStateEntry {
        bundle: row.try_get("bundle")?,
        scope: row.try_get("scope")?,
        key: row.try_get("key")?,
        value: row.try_get("value")?,
        version,
        updated_at: row.try_get("updated_at")?,
    })
}
