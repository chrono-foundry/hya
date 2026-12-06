//! Durable model and reasoning effort preferences.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

use hya_native_v3_wire::domain::{AgentName, OwnerRunId};
use sqlx::Row;

use crate::store::durable_write::MutationKind;
use crate::store::{SessionStore, StoreError};

/// Process-local cache for the three tiny preference tables on file-backed
/// stores owned by `WriteQueue`. Lazily loaded on first read and invalidated on
/// every mutation.
#[derive(Default)]
pub(crate) struct PreferenceCache {
    agent_effort: RwLock<Option<HashMap<String, AgentEffortPreference>>>,
    agent_model: RwLock<Option<Vec<AgentModelPreference>>>,
    model_effort: RwLock<Option<HashMap<(String, String), ModelEffortPreference>>>,
}

impl PreferenceCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn invalidate_all(&self) {
        self.invalidate_agent_effort();
        self.invalidate_agent_model();
        self.invalidate_model_effort();
    }

    fn invalidate_agent_effort(&self) {
        *self
            .agent_effort
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn invalidate_agent_model(&self) {
        *self
            .agent_model
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn invalidate_model_effort(&self) {
        *self
            .model_effort
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

const MAX_AGENT_ID_LENGTH: usize = 1_024;
const MAX_PROVIDER_ID_LENGTH: usize = 1_024;
const MAX_MODEL_ID_LENGTH: usize = 4_096;
const MAX_EFFORT_LENGTH: usize = 64;

/// One persisted effort choice for a stable Agent id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentEffortPreference {
    /// Stable catalog Agent id.
    pub agent_id: String,
    /// Canonical effort label.
    pub effort: String,
    /// Unix timestamp in milliseconds of the last update.
    pub updated_at: i64,
}

impl SessionStore {
    /// List preferences in stable Agent id order.
    pub async fn list_agent_effort_preferences(
        &self,
    ) -> Result<Vec<AgentEffortPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some()
            && let Some(map) = self
                .preferences
                .agent_effort
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            let mut out: Vec<_> = map.values().cloned().collect();
            out.sort_unstable_by(|a, b| a.agent_id.cmp(&b.agent_id));
            return Ok(out);
        }
        let rows = sqlx::query(
            "SELECT agent_id, effort, updated_at FROM agent_effort_preference ORDER BY agent_id",
        )
        .fetch_all(pool)
        .await?;
        let out: Vec<_> = rows
            .into_iter()
            .map(decode_agent_effort_preference)
            .collect::<Result<_, _>>()?;
        if self.write_queue.is_some() {
            let map = out
                .iter()
                .map(|p| (p.agent_id.clone(), p.clone()))
                .collect();
            *self
                .preferences
                .agent_effort
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(map);
        }
        Ok(out)
    }

    /// Read one Agent's preference for live request resolution.
    pub async fn get_agent_effort_preference(
        &self,
        agent_id: &str,
    ) -> Result<Option<AgentEffortPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some() {
            if let Some(map) = self
                .preferences
                .agent_effort
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                return Ok(map.get(agent_id).cloned());
            }
            let rows = sqlx::query(
                "SELECT agent_id, effort, updated_at FROM agent_effort_preference ORDER BY agent_id",
            )
            .fetch_all(pool)
            .await?;
            let mut map = HashMap::with_capacity(rows.len());
            for row in rows {
                let pref = decode_agent_effort_preference(row)?;
                map.insert(pref.agent_id.clone(), pref);
            }
            let result = map.get(agent_id).cloned();
            *self
                .preferences
                .agent_effort
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(map);
            return Ok(result);
        }
        let row = sqlx::query(
            "SELECT agent_id, effort, updated_at FROM agent_effort_preference WHERE agent_id = ?",
        )
        .bind(agent_id)
        .fetch_optional(pool)
        .await?;
        row.map(decode_agent_effort_preference).transpose()
    }

    /// Upsert a preference while holding the runtime owner fence.
    pub async fn upsert_agent_effort_preference(
        &self,
        owner: OwnerRunId,
        agent_id: &str,
        effort: &str,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        validate_agent_effort_preference(agent_id, effort)?;
        let res = self
            .mutate_owned(
                owner,
                MutationKind::Other,
                agent_id.len() + effort.len(),
                (agent_id.to_owned(), effort.to_owned()),
                move |(agent_id, effort), conn| {
                    Box::pin(async move {
                        sqlx::query(
                            "INSERT INTO agent_effort_preference (agent_id, effort, updated_at) VALUES (?, ?, ?)
                             ON CONFLICT(agent_id) DO UPDATE SET
                                effort = excluded.effort, updated_at = excluded.updated_at",
                        )
                        .bind(agent_id)
                        .bind(effort)
                        .bind(updated_at)
                        .execute(conn)
                        .await?;
                        Ok(())
                    })
                },
            )
            .await;
        if res.is_ok() {
            self.preferences.invalidate_agent_effort();
        }
        res
    }

    /// Clear a preference; absent rows are intentionally idempotent.
    pub async fn clear_agent_effort_preference(
        &self,
        owner: OwnerRunId,
        agent_id: &str,
    ) -> Result<(), StoreError> {
        validate_non_empty_trimmed(agent_id, "agent_id", MAX_AGENT_ID_LENGTH)?;
        let res = self
            .mutate_owned(
                owner,
                MutationKind::Other,
                agent_id.len(),
                agent_id.to_owned(),
                move |agent_id, conn| {
                    Box::pin(async move {
                        sqlx::query("DELETE FROM agent_effort_preference WHERE agent_id = ?")
                            .bind(agent_id)
                            .execute(conn)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await;
        if res.is_ok() {
            self.preferences.invalidate_agent_effort();
        }
        res
    }
}

/// One durable base-model preference for a catalog Agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelPreference {
    /// Stable catalog Agent identity that owns this preference.
    pub agent: AgentName,
    /// Provider identity for the selected base model.
    pub provider_id: String,
    /// Provider-local identity for the selected base model.
    pub model_id: String,
}

impl SessionStore {
    /// List every stored Agent model preference in stable Agent-id order.
    ///
    /// The returned rows are decoded and validated before they leave the store,
    /// so a malformed auxiliary row is reported as typed store data rather than
    /// being silently exposed to callers.
    ///
    /// # Errors
    /// Returns a typed store-data error for malformed rows or a SQLite error
    /// when the query cannot be completed.
    pub async fn list_agent_model_preferences(
        &self,
    ) -> Result<Vec<AgentModelPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some()
            && let Some(cached) = self
                .preferences
                .agent_model
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            return Ok(cached.clone());
        }
        let rows = sqlx::query(
            "SELECT agent_id, provider_id, model_id \
             FROM agent_model_preference ORDER BY agent_id",
        )
        .fetch_all(pool)
        .await?;

        let out: Vec<_> = rows
            .into_iter()
            .map(decode_agent_model_preference)
            .collect::<Result<_, _>>()?;
        if self.write_queue.is_some() {
            *self
                .preferences
                .agent_model
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(out.clone());
        }
        Ok(out)
    }

    /// Replace one Agent's durable model preference under the runtime-owner fence.
    ///
    /// The owner claim is checked before and after acquiring the SQLite writer
    /// transaction. The second check keeps the row replacement inside the same
    /// writer transaction that establishes the mutation boundary.
    ///
    /// # Errors
    /// Returns a typed store-data error when an identity is empty or exceeds its
    /// bound, [`StoreError::RuntimeOwnerClaimRequired`] without the matching
    /// owner claim, or a SQLite transaction error.
    pub async fn upsert_agent_model_preference(
        &self,
        owner: OwnerRunId,
        entry: &AgentModelPreference,
    ) -> Result<(), StoreError> {
        validate_agent_model_preference(entry)?;
        let res = self
            .mutate_owned(
                owner,
                MutationKind::Other,
                entry.agent.as_str().len() + entry.provider_id.len() + entry.model_id.len(),
                entry.clone(),
                move |entry, conn| {
                    Box::pin(async move {
                        sqlx::query(
                            "INSERT INTO agent_model_preference (agent_id, provider_id, model_id) \
                 VALUES (?, ?, ?) \
                 ON CONFLICT(agent_id) DO UPDATE SET \
                     provider_id = excluded.provider_id, \
                     model_id = excluded.model_id",
                        )
                        .bind(entry.agent.as_str())
                        .bind(&entry.provider_id)
                        .bind(&entry.model_id)
                        .execute(conn)
                        .await?;
                        Ok(())
                    })
                },
            )
            .await;
        if res.is_ok() {
            self.preferences.invalidate_agent_model();
        }
        res
    }

    /// Remove one Agent's durable model preference under the runtime-owner fence.
    ///
    /// Removing an absent row succeeds, which makes clearing a preference
    /// idempotent while retaining the same owner and input validation rules as
    /// upsert.
    ///
    /// # Errors
    /// Returns a typed store-data error when the Agent identity is empty or
    /// exceeds its bound, [`StoreError::RuntimeOwnerClaimRequired`] without the
    /// matching owner claim, or a SQLite transaction error.
    pub async fn remove_agent_model_preference(
        &self,
        owner: OwnerRunId,
        agent: &AgentName,
    ) -> Result<(), StoreError> {
        validate_non_empty_trimmed(agent.as_str(), "agent_id", MAX_AGENT_ID_LENGTH)?;
        let res = self
            .mutate_owned(
                owner,
                MutationKind::Other,
                agent.as_str().len(),
                agent.clone(),
                move |agent, conn| {
                    Box::pin(async move {
                        sqlx::query("DELETE FROM agent_model_preference WHERE agent_id = ?")
                            .bind(agent.as_str())
                            .execute(conn)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await;
        if res.is_ok() {
            self.preferences.invalidate_agent_model();
        }
        res
    }
}

/// One persisted effort choice for an exact provider/model pair.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelEffortPreference {
    /// Provider route identifier.
    pub provider_id: String,
    /// Provider-local model identifier.
    pub model_id: String,
    /// Canonical effort label.
    pub effort: String,
    /// Unix timestamp in milliseconds of the last update.
    pub updated_at: i64,
}

impl SessionStore {
    /// List preferences in stable provider/model order.
    pub async fn list_model_effort_preferences(
        &self,
    ) -> Result<Vec<ModelEffortPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some()
            && let Some(map) = self
                .preferences
                .model_effort
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            let mut out: Vec<_> = map.values().cloned().collect();
            out.sort_unstable_by(|a, b| {
                a.provider_id
                    .cmp(&b.provider_id)
                    .then_with(|| a.model_id.cmp(&b.model_id))
            });
            return Ok(out);
        }
        let rows = sqlx::query(
            "SELECT provider_id, model_id, effort, updated_at
             FROM model_effort_preference ORDER BY provider_id, model_id",
        )
        .fetch_all(pool)
        .await?;
        let out: Vec<_> = rows
            .into_iter()
            .map(decode_model_effort_preference)
            .collect::<Result<_, _>>()?;
        if self.write_queue.is_some() {
            let map = out
                .iter()
                .map(|p| ((p.provider_id.clone(), p.model_id.clone()), p.clone()))
                .collect();
            *self
                .preferences
                .model_effort
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(map);
        }
        Ok(out)
    }

    /// Read one exact provider/model preference for live request resolution.
    pub async fn get_model_effort_preference(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Option<ModelEffortPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some() {
            if let Some(map) = self
                .preferences
                .model_effort
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                return Ok(map
                    .get(&(provider_id.to_owned(), model_id.to_owned()))
                    .cloned());
            }
            let rows = sqlx::query(
                "SELECT provider_id, model_id, effort, updated_at
                 FROM model_effort_preference ORDER BY provider_id, model_id",
            )
            .fetch_all(pool)
            .await?;
            let mut map = HashMap::with_capacity(rows.len());
            for row in rows {
                let pref = decode_model_effort_preference(row)?;
                map.insert((pref.provider_id.clone(), pref.model_id.clone()), pref);
            }
            let result = map
                .get(&(provider_id.to_owned(), model_id.to_owned()))
                .cloned();
            *self
                .preferences
                .model_effort
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(map);
            return Ok(result);
        }
        let row = sqlx::query(
            "SELECT provider_id, model_id, effort, updated_at
             FROM model_effort_preference WHERE provider_id = ? AND model_id = ?",
        )
        .bind(provider_id)
        .bind(model_id)
        .fetch_optional(pool)
        .await?;
        row.map(decode_model_effort_preference).transpose()
    }

    /// Upsert a preference while holding the runtime owner fence.
    pub async fn upsert_model_effort_preference(
        &self,
        owner: OwnerRunId,
        provider_id: &str,
        model_id: &str,
        effort: &str,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        validate_model_effort_preference(provider_id, model_id, effort)?;
        let res = self
            .mutate_owned(
                owner,
                MutationKind::Other,
                provider_id.len() + model_id.len() + effort.len(),
                (
                    provider_id.to_owned(),
                    model_id.to_owned(),
                    effort.to_owned(),
                ),
                move |(provider_id, model_id, effort), conn| {
                    Box::pin(async move {
                        sqlx::query(
                            "INSERT INTO model_effort_preference
                    (provider_id, model_id, effort, updated_at) VALUES (?, ?, ?, ?)
                 ON CONFLICT(provider_id, model_id) DO UPDATE SET
                    effort = excluded.effort, updated_at = excluded.updated_at",
                        )
                        .bind(provider_id)
                        .bind(model_id)
                        .bind(effort)
                        .bind(updated_at)
                        .execute(conn)
                        .await?;
                        Ok(())
                    })
                },
            )
            .await;
        if res.is_ok() {
            self.preferences.invalidate_model_effort();
        }
        res
    }

    /// Clear a preference; absent rows are intentionally idempotent.
    pub async fn clear_model_effort_preference(
        &self,
        owner: OwnerRunId,
        provider_id: &str,
        model_id: &str,
    ) -> Result<(), StoreError> {
        validate_model_key(provider_id, model_id)?;
        let res = self
            .mutate_owned(
                owner,
                MutationKind::Other,
                provider_id.len() + model_id.len(),
                (provider_id.to_owned(), model_id.to_owned()),
                move |(provider_id, model_id), conn| {
                    Box::pin(async move {
                        sqlx::query(
                            "DELETE FROM model_effort_preference WHERE provider_id = ? AND model_id = ?",
                        )
                        .bind(provider_id)
                        .bind(model_id)
                        .execute(conn)
                        .await?;
                        Ok(())
                    })
                },
            )
            .await;
        if res.is_ok() {
            self.preferences.invalidate_model_effort();
        }
        res
    }
}

fn validate_agent_effort_preference(agent_id: &str, effort: &str) -> Result<(), StoreError> {
    validate_non_empty_trimmed(agent_id, "agent_id", MAX_AGENT_ID_LENGTH)?;
    validate_non_empty_trimmed(effort, "effort", MAX_EFFORT_LENGTH)
}

fn validate_agent_model_preference(entry: &AgentModelPreference) -> Result<(), StoreError> {
    validate_non_empty_trimmed(entry.agent.as_str(), "agent_id", MAX_AGENT_ID_LENGTH)?;
    validate_model_key(&entry.provider_id, &entry.model_id)
}

fn validate_model_effort_preference(
    provider_id: &str,
    model_id: &str,
    effort: &str,
) -> Result<(), StoreError> {
    validate_model_key(provider_id, model_id)?;
    validate_non_empty_trimmed(effort, "effort", MAX_EFFORT_LENGTH)
}

fn validate_model_key(provider_id: &str, model_id: &str) -> Result<(), StoreError> {
    validate_non_empty_trimmed(provider_id, "provider_id", MAX_PROVIDER_ID_LENGTH)?;
    validate_non_empty_trimmed(model_id, "model_id", MAX_MODEL_ID_LENGTH)
}

fn validate_non_empty_trimmed(
    value: &str,
    field: &'static str,
    maximum: usize,
) -> Result<(), StoreError> {
    if value.trim().is_empty() || value.chars().count() > maximum {
        return Err(StoreError::InvalidPreferenceData {
            field,
            detail: format!(
                "must contain a non-whitespace character and be at most {maximum} characters"
            ),
        });
    }
    Ok(())
}

fn decode_agent_effort_preference(
    row: sqlx::sqlite::SqliteRow,
) -> Result<AgentEffortPreference, StoreError> {
    let agent_id: String = row.try_get("agent_id")?;
    let effort: String = row.try_get("effort")?;
    validate_agent_effort_preference(&agent_id, &effort)?;
    Ok(AgentEffortPreference {
        agent_id,
        effort,
        updated_at: row.try_get("updated_at")?,
    })
}

fn decode_agent_model_preference(
    row: sqlx::sqlite::SqliteRow,
) -> Result<AgentModelPreference, StoreError> {
    let agent_id = decode_text(&row, "agent_id")?;
    let provider_id = decode_text(&row, "provider_id")?;
    let model_id = decode_text(&row, "model_id")?;
    let preference = AgentModelPreference {
        agent: AgentName::new(agent_id),
        provider_id,
        model_id,
    };
    validate_agent_model_preference(&preference)?;
    Ok(preference)
}

fn decode_text(row: &sqlx::sqlite::SqliteRow, field: &'static str) -> Result<String, StoreError> {
    row.try_get::<String, _>(field)
        .map_err(|error| StoreError::InvalidPreferenceData {
            field,
            detail: error.to_string(),
        })
}

fn decode_model_effort_preference(
    row: sqlx::sqlite::SqliteRow,
) -> Result<ModelEffortPreference, StoreError> {
    let provider_id: String = row.try_get("provider_id")?;
    let model_id: String = row.try_get("model_id")?;
    let effort: String = row.try_get("effort")?;
    validate_model_effort_preference(&provider_id, &model_id, &effort)?;
    Ok(ModelEffortPreference {
        provider_id,
        model_id,
        effort,
        updated_at: row.try_get("updated_at")?,
    })
}
