//! Session reads shared by embedded hosts, bootstrap, HTTP and gRPC.
//! Keep durable metadata separate from volatile usage, activity and owner state.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt as _;
use hya_api::v2 as pb;
use hya_domain::domain::{CostTotal, ProjectId, Projection, SessionId};
use hya_session::store::application::with_interactive_reads;
use hya_session::store::{SessionInfo, SessionPlacement};

use super::{
    control::{ApiError, CatalogUpdates, parse_project, parse_session},
    runs::SessionRuns,
    service_storage::{SessionEfforts, SessionQueries},
    session_view::{session_cost, session_info},
    sessions::{Sessions, require_session},
};
use crate::{
    core_kernel::kernel::effort_fallback::{EffortLimits, split_effort},
    engine::{EffortSource, SessionEngine, TurnBinding},
    provider::ReasoningEffort,
};
mod index;
use index::{CachedRootMeta, EffortPrefs, MetadataEpoch, SessionEntry};
pub use index::{PlacedRow, ScannedRow, SessionIndex, SessionParents};

/// Local activity and generation, optionally reconciled with another owner.
pub struct SessionStatus {
    pub busy: bool,
    pub runtime_generation: u64,
    pub latest_generation: u64,
    pub reload_pending: bool,
    pub pinned_server_instance: String,
    pub server_update_available: bool,
}

/// Hosts with rolling updates can query the previous generation. This hook
/// receives only live fields and has no access to the projection or cache.
#[async_trait]
pub trait SessionOwner: Send + Sync {
    async fn reconcile(&self, session: SessionId, status: &mut SessionStatus);
}

/// Parent-to-children adjacency map built from a preloaded `session_placements` snapshot.
#[derive(Clone, Debug, Default)]
pub struct SessionTree {
    children: HashMap<SessionId, Vec<SessionId>>,
}

impl SessionTree {
    /// Build a parent-to-children adjacency map from `session_placements`.
    #[must_use]
    pub fn from_placements(placements: &HashMap<SessionId, SessionPlacement>) -> Self {
        let mut children: HashMap<SessionId, Vec<SessionId>> = HashMap::new();
        for (&session, placement) in placements {
            if let Some(parent) = placement.parent {
                children.entry(parent).or_default().push(session);
            }
        }
        for list in children.values_mut() {
            list.sort_unstable();
        }
        Self { children }
    }
}

/// Request-local read capabilities. Share the index only within one host.
/// Neither the calling engine nor a peer resolver survives this borrow.
pub struct SessionReader<'a> {
    engine: &'a SessionEngine,
    queries: &'a dyn SessionQueries,
    preferences: &'a dyn SessionEfforts,
    catalog: &'a CatalogUpdates,
    runs: SessionRuns<'a>,
    index: &'a SessionIndex,
    owner: Option<&'a dyn SessionOwner>,
    skip_descendant_costs: bool,
}

impl<'a> SessionReader<'a> {
    pub fn new(s: &Sessions<'a>, index: &'a SessionIndex) -> Self {
        Self {
            engine: s.engine,
            queries: s.storage.sessions(),
            preferences: s.storage.preferences(),
            catalog: s.controls.catalog(),
            runs: s.runs.for_engine(s.engine),
            index,
            owner: None,
            skip_descendant_costs: false,
        }
    }

    #[must_use]
    pub fn with_owner(mut self, owner: &'a dyn SessionOwner) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Skip descendant cost aggregation and keep `total_cost = own_cost`.
    #[must_use]
    pub fn without_descendant_costs(mut self) -> Self {
        self.skip_descendant_costs = true;
        self
    }

    fn metadata_epoch(&self) -> MetadataEpoch {
        (
            self.catalog.epoch(),
            self.engine.runtime_registry().binding_revision(),
        )
    }

    pub async fn get(&self, session: SessionId) -> Result<pb::SessionInfo, ApiError> {
        with_interactive_reads(async {
            require_session(self.engine, session).await?;
            self.info(session).await
        })
        .await
    }

    pub async fn batch(&self) -> Result<SessionBatch<'_>, ApiError> {
        let epoch = self.metadata_epoch();
        Ok(SessionBatch {
            reader: self,
            epoch,
            prefs: load_effort_prefs(self, epoch).await?,
            bindings: HashMap::new(),
            root_bindings: HashMap::new(),
            outdated_by_root: HashMap::new(),
            root_perm_mode: HashMap::new(),
            cost_mode: if self.skip_descendant_costs {
                CostMode::OwnOnly
            } else {
                CostMode::PerSession
            },
        })
    }

    /// Sessions of one directory share a binding only on the latest generation.
    fn on_latest_generation(&self, s: SessionId) -> bool {
        let g = self.engine.session_generation_info(s);
        g.runtime_generation == g.latest_generation
    }

    async fn with_live_status(
        &self,
        proj: &Projection,
        mut info: pb::SessionInfo,
        total_cost: Option<pb::SessionCost>,
    ) -> pb::SessionInfo {
        info.total_cost = total_cost;
        if let Some(id) = proj.session.id {
            let g = self.engine.session_generation_info(id);
            let mut status = SessionStatus {
                busy: self.runs.is_busy(id),
                runtime_generation: g.runtime_generation,
                latest_generation: g.latest_generation,
                reload_pending: g.reload_pending || g.runtime_generation < g.latest_generation,
                pinned_server_instance: String::new(),
                server_update_available: false,
            };
            if let Some(owner) = self.owner {
                owner.reconcile(id, &mut status).await;
            }
            info.busy = status.busy;
            info.runtime_generation = status.runtime_generation;
            info.latest_generation = status.latest_generation;
            info.reload_pending = status.reload_pending;
            info.pinned_server_instance = status.pinned_server_instance;
            info.server_update_available = status.server_update_available;
        }
        info
    }

    // A descendant can change its cost without changing the parent's
    // projection, so these fields must be recomputed even on a cache hit.
    async fn with_live_fields(
        &self,
        proj: &Projection,
        info: pb::SessionInfo,
    ) -> Result<pb::SessionInfo, ApiError> {
        let total_cost = if self.skip_descendant_costs {
            session_cost(proj.session.cost)
        } else {
            session_cost(self.engine.session_total_cost(proj).await?)
        };
        Ok(self.with_live_status(proj, info, total_cost).await)
    }

    /// Read a projection for a session that the caller has already admitted.
    pub async fn info(&self, session: SessionId) -> Result<pb::SessionInfo, ApiError> {
        let epoch = self.metadata_epoch();
        let times = self
            .queries
            .session_info(session)
            .await?
            .map_or((0, 0), |r| (r.started_millis, r.updated_millis));
        let proj = self.engine.read_projection_shared(session).await?;
        if let Some(info) = self.index.get_session(epoch, session, &proj, times) {
            return self.with_live_fields(&proj, info).await;
        }
        let mut ctx = self.batch().await?;
        let info = ctx.metadata(session, &proj, times).await?;
        self.index
            .put_session(ctx.epoch, session, &proj, times, info.clone());
        self.with_live_fields(&proj, info).await
    }

    /// Every listed session, least recently updated first, with its placement.
    /// Folds no projection; a log without `session_created` has no placement.
    pub async fn placed(&self) -> Result<Vec<PlacedRow>, ApiError> {
        let mut rows = self.queries.list_sessions_in(None).await?;
        // Placements include acknowledged writes, so read them after the list.
        let mut placements = self.queries.session_placements().await?;
        rows.reverse();
        Ok(rows
            .into_iter()
            .map(|r| {
                let p = placements.remove(&r.session);
                (r, p)
            })
            .collect())
    }

    /// Like [`Self::placed`], also returning the full parent-to-children tree
    /// built from the same `session_placements` snapshot for batch cost rollups.
    pub async fn placed_with_tree(&self) -> Result<(Vec<PlacedRow>, SessionTree), ApiError> {
        let mut rows = self.queries.list_sessions_in(None).await?;
        // Placements include acknowledged writes, so read them after the list.
        let mut placements = self.queries.session_placements().await?;
        let tree = SessionTree::from_placements(&placements);
        rows.reverse();
        let placed = rows
            .into_iter()
            .map(|r| {
                let p = placements.remove(&r.session);
                (r, p)
            })
            .collect();
        Ok((placed, tree))
    }

    /// Load the projections of `rows` in order, to render them. They may have
    /// no messages, so that a page costs its rows and not their transcripts.
    pub async fn load(
        &self,
        rows: impl IntoIterator<Item = SessionInfo>,
    ) -> Result<Vec<ScannedRow>, ApiError> {
        let queries = self.queries;
        futures::stream::iter(rows.into_iter().map(|r| async move {
            let p = queries.read_session_head(r.session).await?;
            Ok::<_, ApiError>((r, p))
        }))
        .buffered(12)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
    }

    /// Apply the host's visibility filter before computing offsets and cursors.
    pub async fn list(
        &self,
        req: pb::ListSessionsRequest,
        allowed: Option<&HashSet<String>>,
    ) -> Result<pb::ListSessionsResponse, ApiError> {
        with_interactive_reads(async {
            let proj = (!req.project_id.trim().is_empty())
                .then(|| parse_project(req.project_id.trim()))
                .transpose()?;
            let parent_filter = (!req.parent.is_empty())
                .then(|| parse_session(&req.parent).ok())
                .flatten();
            let off = hya_api::cursor::decode_offset(
                req.page.as_ref().map_or("", |p| p.cursor.as_str()),
            )?;
            let lim = req.page.as_ref().map_or(50, |p| {
                if p.limit == 0 {
                    50
                } else {
                    p.limit.min(500) as usize
                }
            });
            let off = usize::try_from(off).unwrap_or(usize::MAX);

            let mut matched = self.queries.list_sessions_in(proj).await?;
            let placements = self.queries.session_placements().await?;
            if let Some(ids) = allowed {
                matched.retain(|row| ids.contains(&row.session.to_string()));
            }
            // ListSessions paginates by creation time, even when a rename changes store order.
            matched
                .sort_unstable_by_key(|row| std::cmp::Reverse((row.started_millis, row.session)));
            matched.retain(|r| {
                let p = placements.get(&r.session);
                let arch = p.is_some_and(|p| p.archived);
                parent_filter.is_none_or(|pf| p.and_then(|p| p.parent) == Some(pf))
                    && if req.archived_only {
                        arch
                    } else {
                        req.include_archived || !arch
                    }
            });

            let total = matched.len();
            let start = off.min(total);
            let page_end = start.saturating_add(lim).min(total);
            let has_more = total > page_end;
            let next_cursor = if has_more {
                hya_api::cursor::encode_offset(page_end as u64)
            } else {
                String::new()
            };
            let page = pb::PageInfo {
                next_cursor,
                has_more,
            };
            let rows = self.load(matched.drain(start..page_end)).await?;
            let mut ctx = self.batch().await?;
            ctx.with_placements(&placements);
            let refs: Vec<_> = rows.iter().collect();
            Ok(pb::ListSessionsResponse {
                sessions: ctx.render(&refs).await?,
                page: Some(page),
            })
        })
        .await
    }
}

async fn load_effort_prefs(
    reader: &SessionReader<'_>,
    epoch: MetadataEpoch,
) -> Result<Arc<EffortPrefs>, ApiError> {
    if let Some(prefs) = reader.index.get_effort_prefs(epoch) {
        return Ok(prefs);
    }
    let (a, m) = tokio::join!(
        reader.preferences.list_agent_effort_preferences(),
        reader.preferences.list_model_effort_preferences()
    );
    let prefs = Arc::new(EffortPrefs {
        agent: a?
            .into_iter()
            .filter_map(|r| Some((r.agent_id, ReasoningEffort::parse(&r.effort)?)))
            .collect(),
        model: m?
            .into_iter()
            .filter_map(|r| {
                Some((
                    (r.provider_id, r.model_id),
                    ReasoningEffort::parse(&r.effort)?,
                ))
            })
            .collect(),
    });
    reader.index.put_effort_prefs(epoch, Arc::clone(&prefs));
    Ok(prefs)
}

enum CostMode {
    PerSession,
    FromTree(SessionTree),
    OwnOnly,
}

/// Reuse model bindings and preference reads across a single request.
pub struct SessionBatch<'a> {
    reader: &'a SessionReader<'a>,
    epoch: MetadataEpoch,
    bindings: HashMap<(Option<ProjectId>, String), TurnBinding>,
    root_bindings: HashMap<(SessionId, Option<ProjectId>, String), TurnBinding>,
    outdated_by_root: HashMap<SessionId, bool>,
    root_perm_mode: HashMap<SessionId, String>,
    prefs: Arc<EffortPrefs>,
    cost_mode: CostMode,
}
impl SessionBatch<'_> {
    /// Seed this batch with an already resolved binding for the active project.
    pub fn insert_binding(&mut self, p: Option<ProjectId>, w: String, b: TurnBinding) {
        self.bindings.insert((p, w), b);
    }

    /// Skip descendant cost aggregation and keep `total_cost = own_cost`.
    #[must_use]
    pub fn without_descendant_costs(mut self) -> Self {
        self.cost_mode = CostMode::OwnOnly;
        self
    }

    /// Attach a preloaded parent-to-children tree for batch descendant cost
    /// resolution. Has no effect if descendant costs are skipped.
    pub fn with_tree(&mut self, tree: SessionTree) {
        if !matches!(self.cost_mode, CostMode::OwnOnly) {
            self.cost_mode = CostMode::FromTree(tree);
        }
    }

    /// Build and attach a parent-to-children tree from preloaded placements.
    /// Has no effect if descendant costs are skipped.
    pub fn with_placements(&mut self, placements: &HashMap<SessionId, SessionPlacement>) {
        if !matches!(self.cost_mode, CostMode::OwnOnly) {
            self.cost_mode = CostMode::FromTree(SessionTree::from_placements(placements));
        }
    }
    async fn prewarm_bindings<'a>(
        &mut self,
        sessions: impl IntoIterator<Item = (SessionId, &'a Projection)>,
    ) -> Result<(), ApiError> {
        let reader = self.reader;
        let mut pending_root = Vec::new();
        let mut seen_root: HashSet<(SessionId, Option<ProjectId>, String)> =
            self.root_bindings.keys().cloned().collect();
        let mut pending_idle = Vec::new();
        let mut seen_idle: HashSet<(Option<ProjectId>, String)> =
            self.bindings.keys().cloned().collect();
        for (s, p) in sessions {
            if p.session.model.is_none() {
                continue;
            }
            let w = p.session.workdir.as_deref().unwrap_or(".").to_owned();
            if let Some(root) = reader.index.parents.fast_root(reader.queries, s) {
                let rk = (root, p.session.project, w);
                if let Some(cached) = reader.index.get_root_meta(self.epoch, &rk) {
                    self.outdated_by_root.insert(rk.0, cached.outdated);
                    if let Some(mode) = cached.perm_mode {
                        self.root_perm_mode.insert(rk.0, mode);
                    }
                    self.root_bindings.insert(rk, cached.binding);
                    continue;
                }
                if seen_root.insert(rk.clone()) {
                    pending_root.push((rk, s, p));
                }
            } else if !reader.runs.is_busy(s) {
                let ik = (p.session.project, w);
                if seen_idle.insert(ik.clone()) {
                    pending_idle.push((ik, s, p));
                }
            }
        }
        if !pending_root.is_empty() {
            for r in
                futures::future::join_all(pending_root.into_iter().map(|(rk, s, p)| async move {
                    let outdated = reader.engine.session_bundles_outdated(s, p).await?;
                    let binding = reader
                        .engine
                        .bind_session_metadata(s, p, Path::new(&rk.2))
                        .await?;
                    Ok::<_, ApiError>((rk, outdated, binding))
                }))
                .await
            {
                let (rk, outdated, binding) = r?;
                reader.index.put_root_meta(
                    rk.clone(),
                    CachedRootMeta {
                        epoch: self.epoch,
                        outdated,
                        binding: binding.clone(),
                        perm_mode: self.root_perm_mode.get(&rk.0).cloned(),
                    },
                );
                self.outdated_by_root.insert(rk.0, outdated);
                self.root_bindings.insert(rk, binding);
            }
        }
        if !pending_idle.is_empty() {
            for r in
                futures::future::join_all(pending_idle.into_iter().map(|(k, s, p)| async move {
                    if !reader.on_latest_generation(s)
                        || reader.engine.session_bundles_outdated(s, p).await?
                    {
                        return Ok::<_, ApiError>(None);
                    }
                    Ok(Some((
                        k.clone(),
                        reader
                            .engine
                            .bind_session_metadata(s, p, Path::new(&k.1))
                            .await?,
                    )))
                }))
                .await
            {
                if let Some((k, b)) = r? {
                    self.bindings.insert(k, b);
                }
            }
        }
        Ok(())
    }

    pub async fn render(&mut self, rows: &[&ScannedRow]) -> Result<Vec<pb::SessionInfo>, ApiError> {
        let reader = self.reader;
        let epoch = self.epoch;
        let cached = reader.index.get_sessions_batch(epoch, rows);
        let mut missing = Vec::new();
        for (idx, hit) in cached.iter().enumerate() {
            if hit.is_none() {
                let (r, p) = rows[idx];
                missing.push((r.session, p.as_ref()));
            }
        }
        if missing.is_empty() {
            return self
                .finish(rows, cached.into_iter().flatten().collect())
                .await;
        }
        self.prewarm_bindings(missing).await?;
        let mut out = Vec::with_capacity(rows.len());
        let mut to_cache = Vec::new();
        for ((r, p), hit) in rows.iter().zip(cached) {
            if let Some(info) = hit {
                out.push(info);
            } else {
                let times = (r.started_millis, r.updated_millis);
                let info = self.metadata(r.session, p, times).await?;
                to_cache.push((r.session, SessionEntry::new(p, times, info.clone())));
                out.push(info);
            }
        }
        reader.index.put_sessions_batch(epoch, to_cache);
        self.finish(rows, out).await
    }

    // Descendant usage can change without changing the ancestor projection or its
    // metadata epoch. Do not store the tree total in the session metadata cache.
    async fn finish(
        &self,
        rows: &[&ScannedRow],
        infos: Vec<pb::SessionInfo>,
    ) -> Result<Vec<pb::SessionInfo>, ApiError> {
        match &self.cost_mode {
            CostMode::OwnOnly => {
                let mut pending = Vec::with_capacity(infos.len());
                for ((_, proj), info) in rows.iter().zip(infos) {
                    let cost = session_cost(proj.session.cost);
                    pending.push(self.reader.with_live_status(proj, info, cost));
                }
                Ok(futures::stream::iter(pending)
                    .buffered(12)
                    .collect::<Vec<_>>()
                    .await)
            }
            CostMode::FromTree(tree) => {
                let totals = self
                    .resolve_batch_costs(
                        tree,
                        rows.iter().map(|(_, proj)| proj.as_ref()),
                        rows.len(),
                    )
                    .await?;
                let mut pending = Vec::with_capacity(infos.len());
                for (((_, proj), info), total) in rows.iter().zip(infos).zip(totals) {
                    pending.push(
                        self.reader
                            .with_live_status(proj, info, session_cost(total)),
                    );
                }
                Ok(futures::stream::iter(pending)
                    .buffered(12)
                    .collect::<Vec<_>>()
                    .await)
            }
            CostMode::PerSession => {
                let mut pending = Vec::with_capacity(infos.len());
                for ((_, proj), info) in rows.iter().zip(infos) {
                    pending.push(self.reader.with_live_fields(proj, info));
                }
                futures::stream::iter(pending)
                    .buffered(12)
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .collect()
            }
        }
    }

    async fn resolve_batch_costs<'p>(
        &self,
        tree: &SessionTree,
        projections: impl IntoIterator<Item = &'p Projection> + Clone,
        capacity: usize,
    ) -> Result<Vec<CostTotal>, ApiError> {
        let mut own_costs: HashMap<SessionId, CostTotal> = HashMap::with_capacity(capacity);
        let mut reachable: HashSet<SessionId> = HashSet::with_capacity(capacity);
        let mut stack: Vec<SessionId> = Vec::with_capacity(capacity);
        for proj in projections.clone() {
            if let Some(id) = proj.session.id {
                own_costs.insert(id, proj.session.cost);
                if reachable.insert(id) {
                    stack.push(id);
                }
            }
        }
        let mut to_fetch: Vec<SessionId> = Vec::new();
        while let Some(curr) = stack.pop() {
            if let Some(kids) = tree.children.get(&curr) {
                for &child in kids {
                    if reachable.insert(child) {
                        stack.push(child);
                        if !own_costs.contains_key(&child) {
                            to_fetch.push(child);
                        }
                    }
                }
            }
        }
        if !to_fetch.is_empty() {
            let queries = self.reader.queries;
            let fetched = futures::stream::iter(to_fetch.into_iter().map(|id| async move {
                // Only the full read stores a head. A child whose bundle fails to
                // render still has a cost.
                let proj = match queries.read_session_head(id).await {
                    Ok(proj) => proj,
                    Err(_) => queries.read_session_head_core(id).await?,
                };
                Ok::<_, ApiError>((id, proj.session.cost))
            }))
            .buffered(12)
            .collect::<Vec<_>>()
            .await;
            for res in fetched {
                let (id, cost) = res?;
                own_costs.insert(id, cost);
            }
        }
        let mut memo: HashMap<SessionId, CostTotal> = HashMap::with_capacity(reachable.len());
        let mut totals = Vec::with_capacity(capacity);
        for proj in projections {
            let total = match proj.session.id {
                Some(id) => resolve_subtree_cost(id, &tree.children, &own_costs, &mut memo),
                None => proj.session.cost,
            };
            totals.push(total);
        }
        Ok(totals)
    }

    pub async fn render_one(
        &mut self,
        session: SessionId,
        proj: &Projection,
        times: (i64, i64),
    ) -> Result<pb::SessionInfo, ApiError> {
        let info = self.metadata(session, proj, times).await?;
        match &self.cost_mode {
            CostMode::OwnOnly => Ok(self
                .reader
                .with_live_status(proj, info, session_cost(proj.session.cost))
                .await),
            CostMode::FromTree(tree) => {
                let totals = self.resolve_batch_costs(tree, [proj], 1).await?;
                let total = totals.into_iter().next().unwrap_or(proj.session.cost);
                Ok(self
                    .reader
                    .with_live_status(proj, info, session_cost(total))
                    .await)
            }
            CostMode::PerSession => self.reader.with_live_fields(proj, info).await,
        }
    }
    async fn metadata(
        &mut self,
        session: SessionId,
        proj: &Projection,
        (started, updated): (i64, i64),
    ) -> Result<pb::SessionInfo, ApiError> {
        let reader = self.reader;
        let epoch = self.epoch;
        let root = reader.index.parents.fast_root(reader.queries, session);
        let w = proj.session.workdir.as_deref().unwrap_or(".");
        let root_key = root.map(|r| (r, proj.session.project, w.to_owned()));
        let cached_root = root_key
            .as_ref()
            .and_then(|rk| reader.index.get_root_meta(epoch, rk));
        let outdated = if let Some(r) = root
            && let Some(&cached) = self.outdated_by_root.get(&r)
        {
            cached
        } else if let Some(cached) = &cached_root {
            if let Some(r) = root {
                self.outdated_by_root.insert(r, cached.outdated);
            }
            cached.outdated
        } else {
            let v = reader
                .engine
                .session_bundles_outdated(session, proj)
                .await?;
            if let Some(r) = root {
                self.outdated_by_root.insert(r, v);
            }
            v
        };
        let mut info = session_info(proj, started, updated);
        let mut perm_binding = None;
        if let Some(model) = proj.session.model.as_ref() {
            let agent = proj.session.agent.as_ref().map(|a| a.as_str());
            let idle_key = (!outdated
                && reader.on_latest_generation(session)
                && !reader.runs.is_busy(session)
                && proj.session.parent.is_none()
                && proj.session.agent_model_overrides.is_empty())
            .then(|| (proj.session.project, w.to_owned()));
            let binding = if let Some(rk) = root_key.as_ref()
                && let Some(b) = self.root_bindings.get(rk)
            {
                b.clone()
            } else if let Some(cached) = &cached_root {
                if let Some(rk) = root_key.as_ref() {
                    self.root_bindings
                        .insert(rk.clone(), cached.binding.clone());
                }
                cached.binding.clone()
            } else if let Some(k) = idle_key.as_ref()
                && let Some(b) = self.bindings.get(k)
            {
                b.clone()
            } else {
                let b = reader
                    .engine
                    .bind_session_metadata(session, proj, Path::new(w))
                    .await?;
                if let Some(rk) = &root_key {
                    reader.index.put_root_meta(
                        rk.clone(),
                        CachedRootMeta {
                            epoch,
                            outdated,
                            binding: b.clone(),
                            perm_mode: self.root_perm_mode.get(&rk.0).cloned(),
                        },
                    );
                }
                if let Some(rk) = root_key.clone() {
                    self.root_bindings.insert(rk, b.clone());
                }
                if let Some(k) = idle_key {
                    self.bindings.insert(k, b.clone());
                }
                b
            };
            let res = reader.engine.effective_effort_with_preferences(
                model,
                agent,
                None,
                Some(&binding),
                &self.prefs.agent,
                &self.prefs.model,
            );
            perm_binding = Some(binding);
            // Show what the next request sends, given what the model has
            // already rejected in this session. A picked suffix is tried again.
            let mut limits = EffortLimits::of(proj);
            if let (EffortSource::Suffix, Some(e)) = (res.source, res.effort) {
                limits.pick(split_effort(model).0, e);
            }
            let router = reader.engine.provider_router();
            let effort = limits.to_send(router.as_ref(), model, res.effort);
            info.effective_effort = effort.map(|e| e.as_str().to_owned()).unwrap_or_default();
            use {EffortSource as E, pb::EffortSource as P};
            info.effort_source = match res.source {
                E::Suffix => P::Suffix,
                E::Agent => P::Agent,
                E::Preference => P::Preference,
                E::ModelDefault => P::ModelDefault,
                E::GlobalDefault => P::GlobalDefault,
                E::None => P::None,
            } as i32;
        }
        info.bundles_outdated = outdated;
        info.permission_mode = if proj.session.parent.is_none()
            && let Some(m) = proj.session.permission_mode.as_deref()
        {
            let m =
                crate::engine::permission_mode::SessionPermissionMode::from_recorded(m).as_wire();
            self.root_perm_mode.insert(session, m.clone());
            if let Some(rk) = &root_key {
                reader.index.set_root_perm_mode(epoch, rk, m.clone());
            }
            m
        } else if let Some(r) = root
            && let Some(m) = self.root_perm_mode.get(&r)
        {
            m.clone()
        } else if let Some(m) = cached_root.as_ref().and_then(|c| c.perm_mode.as_ref()) {
            if let Some(r) = root {
                self.root_perm_mode.insert(r, m.clone());
            }
            m.clone()
        } else {
            let m = reader
                .engine
                .permission_mode_for_binding(session, perm_binding.as_ref())
                .await?;
            if let Some(r) = root {
                self.root_perm_mode.insert(r, m.clone());
            }
            if let Some(rk) = &root_key {
                reader.index.set_root_perm_mode(epoch, rk, m.clone());
            }
            m
        };
        Ok(info)
    }
}

fn resolve_subtree_cost(
    root: SessionId,
    children: &HashMap<SessionId, Vec<SessionId>>,
    own_costs: &HashMap<SessionId, CostTotal>,
    memo: &mut HashMap<SessionId, CostTotal>,
) -> CostTotal {
    if let Some(&cost) = memo.get(&root) {
        return cost;
    }
    // Iterative post-order DFS for acyclic trees; falls back to a cycle-safe
    // reachable traversal if a corrupt parent cycle is encountered.
    let mut stack: Vec<(SessionId, bool)> = vec![(root, false)];
    let mut visiting: HashSet<SessionId> = HashSet::new();
    let mut saw_cycle = false;
    while let Some((node, expanded)) = stack.pop() {
        if memo.contains_key(&node) {
            continue;
        }
        if expanded {
            visiting.remove(&node);
            if !saw_cycle {
                let mut total = own_costs.get(&node).copied().unwrap_or_default();
                if let Some(kids) = children.get(&node) {
                    for child in kids {
                        if let Some(&child_cost) = memo.get(child) {
                            total.merge(child_cost);
                        }
                    }
                }
                memo.insert(node, total);
            }
        } else if visiting.insert(node) {
            stack.push((node, true));
            if let Some(kids) = children.get(&node) {
                for &child in kids {
                    if memo.contains_key(&child) {
                        continue;
                    }
                    if visiting.contains(&child) {
                        saw_cycle = true;
                    } else {
                        stack.push((child, false));
                    }
                }
            }
        } else {
            saw_cycle = true;
        }
    }
    if !saw_cycle {
        return memo.get(&root).copied().unwrap_or_default();
    }
    let mut visited = HashSet::from([root]);
    let mut queue = vec![root];
    let mut total = own_costs.get(&root).copied().unwrap_or_default();
    while let Some(node) = queue.pop() {
        if let Some(kids) = children.get(&node) {
            for &child in kids {
                if visited.insert(child) {
                    total.merge(own_costs.get(&child).copied().unwrap_or_default());
                    queue.push(child);
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_subtree_cost_aggregates_multilevel_and_partial() {
        let (root, c1, c2, g1) = (
            SessionId::new(),
            SessionId::new(),
            SessionId::new(),
            SessionId::new(),
        );
        let children = HashMap::from([(root, vec![c1, c2]), (c1, vec![g1])]);
        let own_costs = HashMap::from([
            (
                root,
                CostTotal {
                    amount: Some(1.0),
                    partial: false,
                },
            ),
            (
                c1,
                CostTotal {
                    amount: Some(2.0),
                    partial: false,
                },
            ),
            (
                c2,
                CostTotal {
                    amount: None,
                    partial: false,
                },
            ),
            (
                g1,
                CostTotal {
                    amount: None,
                    partial: true,
                },
            ),
        ]);
        let mut memo = HashMap::new();
        let root_total = resolve_subtree_cost(root, &children, &own_costs, &mut memo);
        assert_eq!(root_total.amount, Some(3.0));
        assert!(root_total.partial);

        let c1_total = resolve_subtree_cost(c1, &children, &own_costs, &mut memo);
        assert_eq!(c1_total.amount, Some(2.0));
        assert!(c1_total.partial);

        let c2_total = resolve_subtree_cost(c2, &children, &own_costs, &mut memo);
        assert_eq!(c2_total, CostTotal::default());

        let g1_total = resolve_subtree_cost(g1, &children, &own_costs, &mut memo);
        assert_eq!(g1_total.amount, None);
        assert!(g1_total.partial);
    }

    #[test]
    fn resolve_subtree_cost_guards_against_cycles() {
        let (a, b) = (SessionId::new(), SessionId::new());
        let children = HashMap::from([(a, vec![b]), (b, vec![a])]);
        let own_costs = HashMap::from([
            (
                a,
                CostTotal {
                    amount: Some(1.5),
                    partial: false,
                },
            ),
            (
                b,
                CostTotal {
                    amount: Some(2.5),
                    partial: true,
                },
            ),
        ]);
        let mut memo = HashMap::new();
        let ta = resolve_subtree_cost(a, &children, &own_costs, &mut memo);
        let tb = resolve_subtree_cost(b, &children, &own_costs, &mut memo);
        assert_eq!(ta.amount, Some(4.0));
        assert!(ta.partial);
        assert_eq!(tb.amount, Some(4.0));
        assert!(tb.partial);
    }
}
