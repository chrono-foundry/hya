//! Reconcile desired MCP and plugin sources into the runtime registry, plus MCP control.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use super::runtime_source::{PreparedResult, ReconcileError, SourceId, update_bytes};
use crate::load::files::lock_unpoison;
use crate::plugin::config::PluginSpec;
use crate::plugin::mcp::{McpExposure, McpServerConfig, McpStatus, PreparedMcpServer};
use crate::tool::{ToolNamespace, ToolPermission};
use crate::{
    RuntimeRegistry, RuntimeSource, RuntimeSourceExport, RuntimeSourceKind, RuntimeSourceOwner,
};
use futures::future::BoxFuture;
use hya_domain::domain::ConfigGeneration;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub type McpMap = BTreeMap<String, McpServerConfig>;

pub trait McpControl: Send + Sync {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>>;
    fn upsert(&self, name: String, config: McpServerConfig) -> BoxFuture<'_, Result<(), String>>;
    fn set_enabled(&self, name: String, enabled: bool) -> BoxFuture<'_, Result<bool, String>>;
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>>;
    fn tools(&self) -> BoxFuture<'_, BTreeMap<String, Vec<String>>> {
        Box::pin(async { BTreeMap::new() })
    }
}

pub struct EmptyMcpControl;
impl McpControl for EmptyMcpControl {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>> {
        Box::pin(async { BTreeMap::new() })
    }
    fn upsert(&self, _: String, _: McpServerConfig) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("MCP reconciliation is unavailable".into()) })
    }
    fn set_enabled(&self, _: String, _: bool) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>> {
        Box::pin(async { BTreeMap::new() })
    }
}

/// Replaces the secret references in a server's environment and headers. An
/// error starts with its code.
pub type ResolveMcpSecrets = fn(McpServerConfig) -> Result<McpServerConfig, String>;

#[derive(Clone, PartialEq, Eq)]
pub enum DesiredSpec {
    Mcp(McpServerConfig),
    Plugin(PluginSpec),
}
impl DesiredSpec {
    fn enabled(&self) -> bool {
        !matches!(self, Self::Mcp(s) if s.enabled == Some(false))
    }
}

#[derive(Clone)]
pub struct DesiredSource {
    pub id: SourceId,
    pub spec: DesiredSpec,
}
impl DesiredSource {
    pub fn mcp(id: SourceId, spec: McpServerConfig) -> Self {
        Self {
            id,
            spec: DesiredSpec::Mcp(normalize_mcp(spec)),
        }
    }
    pub fn plugin(id: SourceId, spec: PluginSpec) -> Self {
        Self {
            id,
            spec: DesiredSpec::Plugin(spec),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedState {
    Connecting,
    Ready,
    Failed,
    Removed,
}
#[derive(Clone)]
struct ObservedRecord {
    ticket: Option<u64>,
    state: ObservedState,
    declaration_digest: Option<[u8; 32]>,
    typed_error: Option<String>,
}
impl ObservedRecord {
    fn plain(ticket: Option<u64>, state: ObservedState) -> Self {
        Self {
            ticket,
            state,
            declaration_digest: None,
            typed_error: None,
        }
    }
}

#[derive(Default)]
struct ReconcileState {
    desired_revision: u64,
    desired: BTreeMap<SourceId, DesiredSpec>,
    attempt: BTreeMap<SourceId, u64>,
    observed: BTreeMap<SourceId, ObservedRecord>,
}
pub struct RuntimeReconciler {
    io_tasks: Option<tokio_util::task::TaskTracker>,
    pub registry: Arc<RuntimeRegistry>,
    resolve_secrets: ResolveMcpSecrets,
    state: Mutex<ReconcileState>,
}
pub struct ReconcilePlan {
    tickets: BTreeMap<SourceId, u64>,
    sources: Vec<DesiredSource>,
}

impl RuntimeReconciler {
    #[must_use]
    pub fn new(registry: Arc<RuntimeRegistry>, resolve_secrets: ResolveMcpSecrets) -> Self {
        Self {
            registry,
            resolve_secrets,
            state: Mutex::new(ReconcileState::default()),
            io_tasks: None,
        }
    }
    pub fn with_io_tasks(mut self, tasks: tokio_util::task::TaskTracker) -> Self {
        self.io_tasks = Some(tasks);
        self
    }
    pub fn replace_desired(
        &self,
        desired: Vec<DesiredSource>,
    ) -> Result<ReconcilePlan, ReconcileError> {
        let mut next = BTreeMap::new();
        for s in desired {
            if next.insert(s.id.clone(), s.spec).is_some() {
                return Err(ReconcileError::DuplicateSource(s.id));
            }
        }
        let mut state = lock_unpoison(&self.state);
        self.apply_desired_locked(&mut state, next, &BTreeSet::new())
    }
    pub fn replace_plugins(
        &self,
        specs: Option<Vec<PluginSpec>>,
        explicit: bool,
    ) -> Result<ReconcilePlan, ReconcileError> {
        let mut state = lock_unpoison(&self.state);
        let mut next = state.desired.clone();
        if let Some(specs) = specs {
            next.retain(|id, _| id.kind() != RuntimeSourceKind::Plugin);
            for s in specs {
                next.insert(SourceId::plugin(s.id.clone()), DesiredSpec::Plugin(s));
            }
        }
        let retry = if explicit {
            next.keys().cloned().collect()
        } else {
            BTreeSet::new()
        };
        self.apply_desired_locked(&mut state, next, &retry)
    }
    pub fn replace_config_mcp(
        &self,
        old: &McpMap,
        new: &McpMap,
    ) -> Result<ReconcilePlan, ReconcileError> {
        let mut state = lock_unpoison(&self.state);
        let mut next = state.desired.clone();
        for name in old.keys().filter(|n| !new.contains_key(*n)) {
            next.remove(&SourceId::mcp(name.clone()));
        }
        for (name, spec) in new {
            if old.get(name) != Some(spec) {
                next.insert(
                    SourceId::mcp(name.clone()),
                    DesiredSpec::Mcp(normalize_mcp(spec.clone())),
                );
            }
        }
        self.apply_desired_locked(&mut state, next, &BTreeSet::new())
    }
    pub fn upsert_mcp(
        &self,
        name: String,
        config: McpServerConfig,
    ) -> Result<ReconcilePlan, ReconcileError> {
        let id = SourceId::mcp(name);
        let mut state = lock_unpoison(&self.state);
        let mut next = state.desired.clone();
        next.insert(id.clone(), DesiredSpec::Mcp(normalize_mcp(config)));
        self.apply_desired_locked(&mut state, next, &BTreeSet::from([id]))
    }
    pub fn set_mcp_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<Option<ReconcilePlan>, ReconcileError> {
        let id = SourceId::mcp(name);
        let mut state = lock_unpoison(&self.state);
        let Some(DesiredSpec::Mcp(mut cfg)) = state.desired.get(&id).cloned() else {
            return Ok(None);
        };
        cfg.enabled = Some(enabled);
        let mut next = state.desired.clone();
        next.insert(id.clone(), DesiredSpec::Mcp(normalize_mcp(cfg)));
        self.apply_desired_locked(&mut state, next, &BTreeSet::from([id]))
            .map(Some)
    }
    fn apply_desired_locked(
        &self,
        state: &mut ReconcileState,
        next: BTreeMap<SourceId, DesiredSpec>,
        retry: &BTreeSet<SourceId>,
    ) -> Result<ReconcilePlan, ReconcileError> {
        let rev = state
            .desired_revision
            .checked_add(1)
            .ok_or(ReconcileError::RevisionExhausted)?;
        let removed: BTreeSet<_> = state
            .desired
            .iter()
            .filter(|(id, r)| r.enabled() && next.get(*id).is_none_or(|n| !n.enabled()))
            .map(|(id, _)| id.clone())
            .collect();
        let changed: Vec<_> = next
            .iter()
            .filter(|(id, r)| {
                let spec_diff = state
                    .desired
                    .get(*id)
                    .is_none_or(|o| !o.enabled() || o != *r);
                let retry_failed = retry.contains(*id)
                    && !state.attempt.contains_key(*id)
                    && state
                        .observed
                        .get(*id)
                        .is_none_or(|o| o.state != ObservedState::Ready);
                r.enabled() && (spec_diff || retry_failed)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let sources = changed
            .iter()
            .filter_map(|id| {
                next.get(id).map(|s| DesiredSource {
                    id: id.clone(),
                    spec: s.clone(),
                })
            })
            .collect();
        state.desired_revision = rev;
        state.desired = next;
        state
            .attempt
            .retain(|id, _| state.desired.get(id).is_some_and(DesiredSpec::enabled));
        let mut tickets = BTreeMap::new();
        for id in changed {
            state.attempt.insert(id.clone(), rev);
            state.observed.insert(
                id.clone(),
                ObservedRecord::plain(Some(rev), ObservedState::Connecting),
            );
            tickets.insert(id, rev);
        }
        if !removed.is_empty() {
            self.registry.refresh(|c| {
                c.remove_sources(&removed);
                Ok(())
            })?;
            for id in removed {
                state.attempt.remove(&id);
                state
                    .observed
                    .insert(id, ObservedRecord::plain(None, ObservedState::Removed));
            }
        }
        Ok(ReconcilePlan { tickets, sources })
    }
    fn finish(
        &self,
        plan: &ReconcilePlan,
        result: PreparedResult,
    ) -> Result<Option<ConfigGeneration>, ReconcileError> {
        let id = match &result {
            Ok(s) => s.id().clone(),
            Err((id, _)) => id.clone(),
        };
        let &ticket = plan
            .tickets
            .get(&id)
            .ok_or_else(|| ReconcileError::InvalidPrepared(format!("unexpected source {id}")))?;
        let mut state = lock_unpoison(&self.state);
        match state.attempt.get(&id) {
            Some(&a) if a == ticket => {}
            Some(&a) => {
                return Err(ReconcileError::StaleAttempt {
                    attempted: ticket,
                    current: a,
                });
            }
            None => match state.observed.get(&id).and_then(|o| o.ticket) {
                Some(c) if c > ticket => {
                    return Err(ReconcileError::StaleAttempt {
                        attempted: ticket,
                        current: c,
                    });
                }
                _ if !state.desired.get(&id).is_some_and(DesiredSpec::enabled) => {
                    return Err(ReconcileError::StaleAttempt {
                        attempted: ticket,
                        current: state.desired_revision,
                    });
                }
                _ => {
                    return Err(ReconcileError::InvalidPrepared(format!(
                        "missing active attempt for {id}"
                    )));
                }
            },
        }
        let mut published = None;
        let outcome = match result {
            Err((_, error)) => Err(ReconcileError::PreparationFailed {
                source_id: id.clone(),
                error,
            }),
            Ok(src) => {
                let digest = src.declaration_digest();
                let before = self.registry.effective_manifest().generation;
                let provider_id = src.provider_label();
                let res = self
                    .registry
                    .refresh(|c| c.upsert_sources(vec![src]))
                    .map(|g| {
                        published = (g != before).then_some(g);
                        Some(digest)
                    })
                    .map_err(ReconcileError::Runtime);
                if let Err(err) = &res
                    && id.kind() == RuntimeSourceKind::Plugin
                {
                    let iso = crate::IsolatedSource {
                        id: id.clone(),
                        provider_id: provider_id.clone(),
                        point: format!("source/{provider_id}"),
                        reason: err.to_string(),
                    };
                    tracing::warn!(
                        source = %iso.id,
                        provider = %iso.provider_id,
                        reason = %iso.reason,
                        "isolated invalid plugin source"
                    );
                    let _ = self.registry.refresh(|c| {
                        c.record_isolated_source(iso);
                        Ok(())
                    });
                }
                res
            }
        };
        state.attempt.remove(&id);
        let (obs_state, digest, err) = match &outcome {
            Ok(d) => (ObservedState::Ready, *d, None),
            Err(ReconcileError::PreparationFailed { error, .. }) => {
                (ObservedState::Failed, None, Some(error.clone()))
            }
            Err(e) => (ObservedState::Failed, None, Some(e.to_string())),
        };
        state.observed.insert(
            id,
            ObservedRecord {
                ticket: Some(ticket),
                state: obs_state,
                declaration_digest: digest,
                typed_error: err,
            },
        );
        outcome.map(|_| published)
    }
    pub async fn reconcile_plan(
        &self,
        plan: ReconcilePlan,
        stop: tokio_util::sync::CancellationToken,
    ) -> Result<(), ReconcileError> {
        if plan.tickets.is_empty() {
            return Ok(());
        }
        let _cancel = CancelUnfinished {
            state: &self.state,
            tickets: &plan.tickets,
        };
        let mut set = tokio::task::JoinSet::new();
        let mut tasks = BTreeMap::new();
        for source in plan.sources.iter().cloned() {
            let id = source.id.clone();
            let resolve_secrets = self.resolve_secrets;
            let h = set.spawn(crate::plugin::child_io::io_tasks::scope(
                self.io_tasks.clone(),
                async move {
                    match source.spec {
                        DesiredSpec::Mcp(c) => match resolve_secrets(c) {
                            Ok(c) => prepare_mcp(source.id, c, None).await,
                            Err(e) => Err((source.id, e)),
                        },
                        DesiredSpec::Plugin(p) => {
                            crate::load::plugin_adapter::prepare_plugin_source(source.id, p).await
                        }
                    }
                },
            ));
            tasks.insert(h.id(), id);
        }
        let mut first_error = None;
        loop {
            let joined = tokio::select! {
                biased;
                () = stop.cancelled() => {
                    set.abort_all();
                    while set.join_next().await.is_some() {}
                    return Err(ReconcileError::InvalidPrepared("runtime reconciliation cancelled".into()));
                }
                j = set.join_next_with_id() => match j { Some(j) => j, None => break },
            };
            let res = match joined {
                Ok((id, r)) => {
                    tasks.remove(&id);
                    r
                }
                Err(e) => {
                    let src = tasks.remove(&e.id()).ok_or_else(|| {
                        ReconcileError::InvalidPrepared(format!(
                            "source preparation task {} had no source ticket",
                            e.id()
                        ))
                    })?;
                    Err((src, format!("SOURCE_PREPARE_TASK_FAILED: {e}")))
                }
            };
            if let Err(e) = self.finish(&plan, res) {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Fails every attempt of a plan that `finish` did not reach, when `reconcile_plan` is stopped
/// or its future is dropped; otherwise the stale attempt blocks identical upserts and retries.
struct CancelUnfinished<'a> {
    state: &'a Mutex<ReconcileState>,
    tickets: &'a BTreeMap<SourceId, u64>,
}
impl Drop for CancelUnfinished<'_> {
    fn drop(&mut self) {
        let mut state = lock_unpoison(self.state);
        for (id, &ticket) in self.tickets {
            if state.attempt.get(id) == Some(&ticket) {
                state.attempt.remove(id);
                state.observed.insert(
                    id.clone(),
                    ObservedRecord {
                        ticket: Some(ticket),
                        state: ObservedState::Failed,
                        declaration_digest: None,
                        typed_error: Some("cancelled".into()),
                    },
                );
            }
        }
    }
}

pub struct RuntimeMcpControl {
    reconciler: Arc<RuntimeReconciler>,
}
impl RuntimeMcpControl {
    #[must_use]
    pub fn new(reconciler: Arc<RuntimeReconciler>) -> Self {
        Self { reconciler }
    }
    async fn run_plan<T>(&self, plan: ReconcilePlan, ok: T) -> Result<T, String> {
        match self
            .reconciler
            .reconcile_plan(plan, tokio_util::sync::CancellationToken::new())
            .await
        {
            Ok(()) | Err(ReconcileError::PreparationFailed { .. }) => Ok(ok),
            Err(e) => Err(e.to_string()),
        }
    }
}

impl McpControl for RuntimeMcpControl {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>> {
        Box::pin(async move {
            let state = lock_unpoison(&self.reconciler.state);
            let eff = self.reconciler.registry.effective_manifest();
            let keys: BTreeSet<_> = state
                .desired
                .keys()
                .chain(state.observed.keys())
                .chain(eff.sources.keys())
                .filter(|s| s.kind() == RuntimeSourceKind::Mcp)
                .cloned()
                .collect();
            keys.into_iter()
                .map(|src| {
                    let obs = state.observed.get(&src);
                    let eff_src = eff.sources.get(&src);
                    let matched = obs
                        .and_then(|o| o.declaration_digest)
                        .zip(eff_src)
                        .is_some_and(|(d, m)| d == m.declaration_digest);
                    let v = match obs.map_or(ObservedState::Removed, |o| o.state) {
                        ObservedState::Connecting => McpStatus::Connecting,
                        ObservedState::Ready if matched => McpStatus::Connected,
                        ObservedState::Failed => McpStatus::Failed {
                            error: obs
                                .and_then(|o| o.typed_error.clone())
                                .unwrap_or_else(|| "MCP reconciliation failed".into()),
                        },
                        ObservedState::Removed if state.desired.contains_key(&src) => {
                            McpStatus::Disabled
                        }
                        ObservedState::Ready | ObservedState::Removed => McpStatus::Failed {
                            error: format!(
                                "MCP source is not effective in generation {}",
                                eff.generation.get()
                            ),
                        },
                    };
                    (src.configured_id().to_string(), v)
                })
                .collect()
        })
    }
    fn upsert(&self, name: String, config: McpServerConfig) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if !crate::plugin::mcp::valid_server_name(&name) {
                return Err(format!(
                    "MCP server name `{name}` must be a valid namespace segment"
                ));
            }
            let plan = self
                .reconciler
                .upsert_mcp(name, config)
                .map_err(|e| e.to_string())?;
            self.run_plan(plan, ()).await
        })
    }
    fn set_enabled(&self, name: String, enabled: bool) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            let Some(plan) = self
                .reconciler
                .set_mcp_enabled(&name, enabled)
                .map_err(|e| e.to_string())?
            else {
                return Ok(false);
            };
            self.run_plan(plan, true).await
        })
    }
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>> {
        Box::pin(async move {
            self.reconciler
                .registry
                .effective_manifest()
                .sources
                .into_iter()
                .filter(|(s, _)| s.kind() == RuntimeSourceKind::Mcp)
                .flat_map(|(_, m)| {
                    m.resources
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<Vec<_>>()
                })
                .collect()
        })
    }
    fn tools(&self) -> BoxFuture<'_, BTreeMap<String, Vec<String>>> {
        Box::pin(async move {
            self.reconciler
                .registry
                .effective_manifest()
                .sources
                .into_iter()
                .filter(|(s, _)| s.kind() == RuntimeSourceKind::Mcp)
                .map(|(s, m)| (s.configured_id().to_string(), m.exports))
                .collect()
        })
    }
}

struct McpOwner(PreparedMcpServer);
impl RuntimeSourceOwner for McpOwner {
    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.shutdown())
    }
    fn has_stopped(&self) -> bool {
        self.0.is_closed()
    }
}

pub(super) fn normalize_mcp(mut spec: McpServerConfig) -> McpServerConfig {
    spec.enabled = Some(spec.enabled != Some(false));
    spec.env = Some(spec.env.unwrap_or_default());
    let default_ms = crate::plugin::mcp::client::DEFAULT_CALL_TIMEOUT.as_millis() as u64;
    spec.timeout_ms = Some(spec.timeout_ms.unwrap_or(default_ms));
    spec.transport = Some(match (spec.url.is_some(), spec.transport.as_deref()) {
        (false, _) => "stdio".into(),
        (true, None | Some("http" | "streamable_http")) => "http".into(),
        (true, Some(v)) => v.into(),
    });
    spec
}

/// Start a server. A stdio server runs in `dir`, or in the directory of this process.
pub(super) async fn prepare_mcp(
    id: SourceId,
    config: McpServerConfig,
    dir: Option<PathBuf>,
) -> PreparedResult {
    use crate::plugin::mcp::{prepare, prepare_in};
    let name = id.configured_id().to_string();
    let server = match dir {
        Some(dir) => prepare_in(name, config.clone(), dir).await,
        None => prepare(name, config.clone()).await,
    }
    .map_err(|e| (id.clone(), format!("MCP_START_FAILED: {e}")))?;
    let (tools, resources) = (server.tools_with_effects(), server.resources());
    let prefix = format!("mcp__{}__", server.name());
    let ns = Arc::new(ToolNamespace {
        name: format!("mcp__{}", server.name()),
        description: config.description.clone(),
        instructions: server.instructions().map(str::to_owned),
    });
    let mut h = Sha256::new();
    h.update(b"hya:mcp-declaration:v2\0");
    let mut field = |value: serde_json::Result<Vec<u8>>| {
        if let Ok(bytes) = value {
            update_bytes(&mut h, &bytes);
        }
    };
    field(serde_json::to_vec(&ns));
    field(serde_json::to_vec(&(
        config.exposure,
        &config.tool_exposure,
    )));
    field(serde_json::to_vec(&resources));
    for (tool, effect) in tools {
        field(serde_json::to_vec(&tool.schema()));
        if let Some(effect) = effect {
            field(serde_json::to_vec(effect));
        }
    }
    let exports = tools
        .iter()
        .filter_map(|(t, eff)| {
            let name = t.name();
            let source = server.source_tool_name(name);
            let exp = config
                .exposure_of(source.unwrap_or_else(|| name.strip_prefix(&prefix).unwrap_or(name)));
            (exp != McpExposure::Hidden).then(|| {
                RuntimeSourceExport::tool(name, name, Vec::new(), t.clone(), ToolPermission::Mcp)
                    .with_effect_selector(eff.clone())
                    .with_code_only(exp == McpExposure::Code)
                    .with_namespace(Some(ns.clone()))
            })
        })
        .collect();
    let digest: [u8; 32] = h.finalize().into();
    let src = RuntimeSource::new(id, digest, Arc::new(McpOwner(server)), exports)
        .with_resources(resources);
    Ok(src)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    fn reconciler() -> Arc<RuntimeReconciler> {
        let catalog = Arc::new(
            crate::agent_catalog::AgentCatalog::new(Arc::new(
                crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap(),
            ))
            .unwrap(),
        );
        Arc::new(RuntimeReconciler::new(
            Arc::new(RuntimeRegistry::new(
                crate::tool::ToolRegistry::default(),
                catalog,
            )),
            Ok,
        ))
    }

    // A stdio MCP server that never answers the handshake.
    fn silent_server() -> McpServerConfig {
        McpServerConfig {
            command: vec!["sleep".into(), "5".into()],
            ..McpServerConfig::default()
        }
    }

    #[tokio::test]
    async fn cancelled_reconcile_fails_the_attempt_and_allows_a_retry() {
        let r = reconciler();
        let plan = r.upsert_mcp("dropped".into(), silent_server()).unwrap();
        let run = r.reconcile_plan(plan, CancellationToken::new());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), run)
                .await
                .is_err()
        );
        let plan = r.upsert_mcp("stopped".into(), silent_server()).unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(r.reconcile_plan(plan, stop).await.is_err());

        let status = RuntimeMcpControl::new(r.clone()).status().await;
        for name in ["dropped", "stopped"] {
            assert!(
                matches!(status.get(name), Some(McpStatus::Failed { error }) if error == "cancelled"),
                "{name}: {status:?}"
            );
            assert!(
                !lock_unpoison(&r.state)
                    .attempt
                    .contains_key(&SourceId::mcp(name))
            );
            let retry = r.upsert_mcp(name.into(), silent_server()).unwrap();
            assert!(
                !retry.tickets.is_empty(),
                "{name}: identical upsert is a no-op"
            );
        }
    }
}
