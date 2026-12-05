//! `/v2` process domain: health, location, config, and
//! the aggregated bootstrap snapshot.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use axum::Router;
use axum::extract::{Query, State};
use axum::routing::{get, post};
use futures::stream::StreamExt as _;

use super::Json;
use serde_json::Value;

use crate::server::ServerState;
use hya_api::v2 as pb;

use super::{V2Error, catalog_scope, request_scope};

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/v2/health", get(health))
        .route("/v2/location", get(location))
        .route(
            "/v2/config",
            get(get_config).patch(axum::routing::patch(update_config)),
        )
        .route("/v2/bootstrap", get(bootstrap))
        .route("/v2/tui-hydrate", post(hydrate_tui))
}

/// Liveness and version. A server that has started shutting down answers
/// `unavailable`, so a client probing it after its stream ended knows the
/// server is going away (ADR-0023).
async fn health(State(st): State<ServerState>) -> Result<Json<pb::GetHealthResponse>, V2Error> {
    if st.streams.is_closing() {
        return Err(V2Error::unavailable("the server is shutting down"));
    }
    Ok(Json(pb::GetHealthResponse {
        ok: true,
        version: crate::version::BACKEND_VERSION.to_owned(),
    }))
}

async fn location(
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::LocationInfo>, V2Error> {
    let request: pb::GetLocationRequest = super::query_request(&[], &query)?;
    let scope = request_scope(&request.directory)?;
    Ok(Json(location_info(scope.as_deref())))
}

/// The backend has no working directory of its own (ADR-0024): `directory`
/// echoes the request's scope, empty when it named none.
fn location_info(scope: Option<&std::path::Path>) -> pb::LocationInfo {
    pb::LocationInfo {
        directory: scope
            .map(|scope| scope.to_string_lossy().into_owned())
            .unwrap_or_default(),
        hostname: hostname(),
        pid: std::process::id(),
        version: crate::version::BACKEND_VERSION.to_owned(),
    }
}

fn hostname() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: gethostname writes at most `buffer.len()` bytes into the
    // provided buffer and the return value is checked before reading.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return "unknown".to_owned();
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

async fn get_config(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::GetConfigResponse>, V2Error> {
    let _request: pb::GetConfigRequest = super::query_request(&[], &query)?;
    Ok(Json(pb::GetConfigResponse {
        values: Some(super::convert::to_struct(st.global.config().await)),
    }))
}

async fn update_config(
    State(st): State<ServerState>,
    Json(request): Json<pb::UpdateConfigRequest>,
) -> Result<Json<pb::GetConfigResponse>, V2Error> {
    let patch = request
        .patch
        .as_ref()
        .map(super::convert::from_struct)
        .unwrap_or_else(|| Value::Object(Default::default()));
    if !patch.is_object() {
        return Err(V2Error::invalid_argument("config patch must be an object"));
    }
    let current = st.global.config().await;
    let merged = merge_objects(current, patch);
    st.global.update_config(merged.clone()).await;
    Ok(Json(pb::GetConfigResponse {
        values: Some(super::convert::to_struct(merged)),
    }))
}

/// Deep-merge `patch` into `base`; non-object leaves in `patch` replace.
fn merge_objects(base: Value, patch: Value) -> Value {
    match (base, patch) {
        (Value::Object(mut base), Value::Object(patch)) => {
            for (key, value) in patch {
                let merged = match base.remove(&key) {
                    Some(existing) => merge_objects(existing, value),
                    None => value,
                };
                base.insert(key, merged);
            }
            Value::Object(base)
        }
        (_, patch) => patch,
    }
}

async fn bootstrap(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::Bootstrap>, V2Error> {
    let request: pb::GetBootstrapRequest = super::query_request(&[], &query)?;
    // Without a scope the catalog rows are the global (project-less) view.
    let place = catalog_scope(&st, &request.directory)
        .await?
        .with_trust(&st)
        .await?;

    let agents = super::catalog::agent_rows(&st, &place).await?;
    let snapshot = st.engine.provider_catalog_snapshot();
    let models = super::catalog::model_rows(&snapshot);
    let providers = super::catalog::provider_rows(&st, &snapshot).await;
    let commands = super::catalog::command_rows(&st, &place).await?;
    let skills = super::catalog::skill_rows(&st, &place);
    let tools = super::catalog::tool_rows(&st);
    // What a full-mode session here reads into its initial context (`--pure` reads none).
    let context_files = match place.workdir() {
        Some(workdir) if !st.pure_guidance => crate::engine::context_file_entries(workdir)
            .into_iter()
            .map(|entry| pb::ContextFile {
                path: entry.path.to_string_lossy().into_owned(),
                scope: entry.scope.to_owned(),
                bytes: entry.bytes,
            })
            .collect(),
        _ => Vec::new(),
    };

    Ok(Json(pb::Bootstrap {
        location: Some(location_info(place.workdir())),
        config: Some(super::convert::to_struct(st.global.config().await)),
        agents,
        models,
        providers,
        commands,
        skills,
        tools,
        interactions: Vec::new(),
        saved_rules: super::catalog::saved_rule_rows(&st).await?,
        sessions_cursor: String::new(),
        context_files,
    }))
}

/// One-round-trip TUI startup hydration: process identity, trust check,
/// optional project ensure, scoped catalogs with diagnostics, sessions,
/// initial session selection (or ephemeral creation) with trailing messages
/// and todos, TUI extensions, and bundle inventory.
async fn hydrate_tui(
    State(st): State<ServerState>,
    Json(request): Json<pb::HydrateTuiRequest>,
) -> Result<Json<pb::HydrateTuiResponse>, V2Error> {
    let known = super::catalog::validate_known_digests(&request.known_extensions)?;
    let requested_dir = request_scope(&request.directory)?;

    let canonical_dir = if !request.remote {
        match requested_dir.as_deref() {
            Some(dir) => Some(super::project::canonical_workdir(
                dir.to_string_lossy().as_ref(),
            )?),
            None => None,
        }
    } else {
        None
    };

    // Resolve enclosing project and evaluate project trust before exposing
    // project-scoped catalogs or performing any ensure/session mutations.
    let resolved_project = match canonical_dir.as_deref() {
        Some(dir) => {
            crate::engine::catalog_scope::resolve_project(st.engine.store(), Path::new(dir)).await?
        }
        None => None,
    };

    let mut trust_entries = Vec::new();
    let mut trusted = true;
    if !request.remote
        && let Some(dir) = canonical_dir.as_deref()
    {
        let mut seen_paths = HashSet::new();
        let mut seen_canonical = HashSet::new();
        let candidate_paths = std::iter::once(dir.to_owned()).chain(
            resolved_project
                .iter()
                .flat_map(|project| project.roots.iter().cloned()),
        );
        for candidate in candidate_paths {
            if !seen_paths.insert(candidate.clone()) {
                continue;
            }
            if let Some(view) = super::project::project_trust_view(&st, &candidate)?
                && seen_canonical.insert(view.canonical_path.clone())
            {
                if view.trust != "all" && view.trust != "limited" {
                    trusted = false;
                }
                trust_entries.push(view);
            }
        }
    }

    if !trusted {
        let active_project = match &resolved_project {
            Some(project) => Some(super::project::project_info(&st, project, None).await?),
            None => None,
        };
        return Ok(Json(pb::HydrateTuiResponse {
            location: Some(location_info(canonical_dir.as_deref().map(Path::new))),
            trusted: false,
            active_project,
            trust: trust_entries,
            ..Default::default()
        }));
    }

    let (active_project_model, project_created) = if !request.remote
        && request.ensure_project
        && let Some(dir) = canonical_dir.as_deref()
    {
        let (project, created) = super::project::ensure_project_for_path(&st, dir).await?;
        (Some(project), created)
    } else {
        (resolved_project, false)
    };

    let scope_dir = if request.remote {
        ""
    } else {
        canonical_dir.as_deref().unwrap_or("")
    };
    let place = catalog_scope(&st, scope_dir).await?.with_trust(&st).await?;

    let snapshot = st.engine.provider_catalog_snapshot();
    let models = super::catalog::model_rows(&snapshot);
    let protocols = super::catalog::provider_protocols(&st);
    let (skills, skill_diagnostics) = super::catalog::skill_listing(&st, &place);
    let tools = super::catalog::tool_rows(&st);
    let context_files = match place.workdir() {
        Some(workdir) if !st.pure_guidance => crate::engine::context_file_entries(workdir)
            .into_iter()
            .map(|entry| pb::ContextFile {
                path: entry.path.to_string_lossy().into_owned(),
                scope: entry.scope.to_owned(),
                bytes: entry.bytes,
            })
            .collect(),
        _ => Vec::new(),
    };
    let location = location_info(place.workdir());

    struct ScannedSession {
        id: hya_native_v3_wire::domain::SessionId,
        started: i64,
        updated: i64,
        projection: std::sync::Arc<hya_native_v3_wire::domain::Projection>,
        parent: Option<hya_native_v3_wire::domain::SessionId>,
        project: Option<hya_native_v3_wire::domain::ProjectId>,
        archived: bool,
        ephemeral: bool,
    }

    let scan_sessions_fut = async {
        let mut store_rows = st.engine.store().list_sessions_in(None).await?;
        // Read all sessions once (newest-first, matching `Session.List`),
        // replaying cold projections concurrently across the store read pool.
        store_rows.reverse();
        let engine = st.engine.clone();
        let results: Vec<Result<ScannedSession, V2Error>> =
            futures::stream::iter(store_rows.into_iter().map(|row| {
                let engine = engine.clone();
                async move {
                    let projection = engine.read_projection_shared(row.session).await?;
                    let parent = projection.session.parent;
                    let project = projection.session.project;
                    let archived = projection.session.is_archived();
                    let ephemeral = projection.session.ephemeral;
                    Ok(ScannedSession {
                        id: row.session,
                        started: row.started_millis,
                        updated: row.updated_millis,
                        projection,
                        parent,
                        project,
                        archived,
                        ephemeral,
                    })
                }
            }))
            .buffered(12)
            .collect()
            .await;
        results.into_iter().collect::<Result<Vec<_>, _>>()
    };

    let (
        agents,
        providers,
        commands_res,
        interactions,
        saved_rules,
        config_value,
        scanned_res,
        tui_extensions_res,
        bundles_res,
        info_ctx_res,
    ) = tokio::join!(
        super::catalog::agent_rows(&st, &place),
        super::catalog::provider_rows(&st, &snapshot),
        super::catalog::command_listing(&st, &place, None),
        super::interaction::all_interactions(&st),
        super::catalog::saved_rule_rows(&st),
        st.global.config(),
        scan_sessions_fut,
        super::catalog::tui_extension_rows(&st, &place, &known),
        super::catalog::bundle_summaries(&st, place.workdir()),
        super::session::SessionInfoContext::load(&st),
    );
    let agents = agents?;
    let (commands, command_diagnostics) = commands_res?;
    let saved_rules = saved_rules?;
    let scanned = scanned_res?;
    let tui_extensions = tui_extensions_res?;
    let bundles = bundles_res.unwrap_or_default();
    let mut info_ctx = info_ctx_res?;
    if let (Some(project), Some(workdir)) =
        (active_project_model.as_ref(), canonical_dir.as_deref())
        && let Ok(bound) = place.bind(&st).await
    {
        info_ctx.insert_binding(Some(project.id), workdir.to_owned(), bound);
    }

    let bootstrap_snapshot = pb::Bootstrap {
        location: Some(location.clone()),
        config: Some(super::convert::to_struct(config_value)),
        agents,
        models,
        providers,
        commands,
        skills,
        tools,
        interactions: interactions.clone(),
        saved_rules,
        sessions_cursor: String::new(),
        context_files,
    };

    let active_listed: Vec<&ScannedSession> = scanned
        .iter()
        .filter(|entry| !entry.archived)
        .take(500)
        .collect();
    info_ctx
        .prewarm_bindings(
            &st,
            active_listed
                .iter()
                .map(|entry| (entry.id, entry.projection.as_ref())),
        )
        .await?;
    let mut sessions = Vec::with_capacity(active_listed.len());
    for entry in active_listed {
        sessions.push(
            super::session::projection_info_from_projection(
                &st,
                entry.id,
                &entry.projection,
                entry.started,
                entry.updated,
                Some(&mut info_ctx),
            )
            .await?,
        );
    }

    let active_project_id = active_project_model.as_ref().map(|project| project.id);
    let mut initial_session_id: Option<hya_native_v3_wire::domain::SessionId> = None;
    let mut initial_session_info: Option<pb::SessionInfo> = None;
    let mut initial_session_projection: Option<
        std::sync::Arc<hya_native_v3_wire::domain::Projection>,
    > = None;
    let mut initial_session_created = false;
    let mut initial_session_resumed = false;
    let mut initial_session_missing = String::new();

    if !request.resume_session.is_empty() {
        match super::session::parse_session(request.resume_session.trim()) {
            Ok(id) if st.engine.session_exists(id).await? => {
                if request.unarchive_initial {
                    let projection = st.engine.read_projection_shared(id).await?;
                    if projection.session.is_archived() {
                        st.engine.unarchive_session(id).await?;
                    }
                }
                let info = super::session::projection_info(&st, id).await?;
                if !info.archived && !sessions.iter().any(|s| s.id == info.id) {
                    sessions.insert(0, info.clone());
                }
                initial_session_id = Some(id);
                initial_session_info = Some(info);
                initial_session_resumed = true;
            }
            _ => {
                initial_session_missing =
                    format!(" · session {} not found", request.resume_session);
            }
        }
    } else if request.resume_picker {
        // Picker mode: leave `initial_session` unset so the TUI shows its picker.
    } else if !request.session.is_empty() {
        match super::session::parse_session(request.session.trim()) {
            Ok(id) if st.engine.session_exists(id).await? => {
                let info = super::session::projection_info(&st, id).await?;
                initial_session_id = Some(id);
                initial_session_info = Some(info);
            }
            _ => {
                initial_session_missing = format!(" · session {} not found", request.session);
            }
        }
    } else if request.continue_session {
        if let Some(project_id) = active_project_id {
            let best = scanned
                .iter()
                .filter(|entry| {
                    entry.parent.is_none() && !entry.archived && entry.project == Some(project_id)
                })
                .fold(None::<&ScannedSession>, |best, entry| match best {
                    Some(cur) if cur.updated >= entry.updated => Some(cur),
                    _ => Some(entry),
                });
            if let Some(chosen) = best {
                let info = super::session::projection_info_from_projection(
                    &st,
                    chosen.id,
                    &chosen.projection,
                    chosen.started,
                    chosen.updated,
                    Some(&mut info_ctx),
                )
                .await?;
                initial_session_id = Some(chosen.id);
                initial_session_info = Some(info);
                initial_session_projection = Some(std::sync::Arc::clone(&chosen.projection));
            } else {
                initial_session_missing = " · no earlier session in this project".to_owned();
            }
        } else {
            initial_session_missing = if request.remote {
                " · --continue needs a project".to_owned()
            } else {
                " · no earlier session in this project".to_owned()
            };
        }
    } else if !request.remote
        && let Some(project) = active_project_model.as_ref()
    {
        let project_id = project.id;
        // Collect pending interaction session ids to prioritize waiting root trees.
        let interaction_sessions: HashSet<String> = interactions
            .iter()
            .filter(|ask| !ask.session.is_empty())
            .map(|ask| ask.session.clone())
            .collect();
        let project_entries: Vec<&ScannedSession> = scanned
            .iter()
            .filter(|entry| entry.project == Some(project_id))
            .collect();
        let durable_roots: Vec<&ScannedSession> = project_entries
            .iter()
            .copied()
            .filter(|entry| entry.parent.is_none() && !entry.ephemeral)
            .collect();
        fn pick_newest<'a>(candidates: &[&'a ScannedSession]) -> Option<&'a ScannedSession> {
            candidates
                .iter()
                .copied()
                .fold(None::<&'a ScannedSession>, |best, entry| match best {
                    Some(cur) if cur.updated >= entry.updated => Some(cur),
                    _ => Some(entry),
                })
        }
        let waiting_roots: Vec<&ScannedSession> = if interaction_sessions.is_empty() {
            Vec::new()
        } else {
            durable_roots
                .iter()
                .copied()
                .filter(|root| {
                    let mut tree = HashSet::from([root.id]);
                    let mut changed = true;
                    while changed {
                        changed = false;
                        for entry in &project_entries {
                            if let Some(parent) = entry.parent
                                && tree.contains(&parent)
                                && tree.insert(entry.id)
                            {
                                changed = true;
                            }
                        }
                    }
                    tree.iter()
                        .any(|id| interaction_sessions.contains(&id.to_string()))
                })
                .collect()
        };
        let prior = pick_newest(&waiting_roots).or_else(|| pick_newest(&durable_roots));
        if let Some(chosen) = prior {
            let (info, chosen_projection) = if chosen.archived && request.unarchive_initial {
                st.engine.unarchive_session(chosen.id).await?;
                let fresh = st.engine.read_projection_shared(chosen.id).await?;
                let info = super::session::projection_info_from_projection(
                    &st,
                    chosen.id,
                    &fresh,
                    chosen.started,
                    chosen.updated,
                    Some(&mut info_ctx),
                )
                .await?;
                (info, fresh)
            } else {
                let id_str = chosen.id.to_string();
                let info = match sessions.iter().find(|s| s.id == id_str).cloned() {
                    Some(info) => info,
                    None => {
                        super::session::projection_info_from_projection(
                            &st,
                            chosen.id,
                            &chosen.projection,
                            chosen.started,
                            chosen.updated,
                            Some(&mut info_ctx),
                        )
                        .await?
                    }
                };
                (info, std::sync::Arc::clone(&chosen.projection))
            };
            if !info.archived && !sessions.iter().any(|s| s.id == info.id) {
                sessions.insert(0, info.clone());
            }
            initial_session_id = Some(chosen.id);
            initial_session_info = Some(info);
            initial_session_projection = Some(chosen_projection);
            initial_session_resumed = true;
        } else if request.create_ephemeral_if_none {
            let create_req = pb::CreateSessionRequest {
                project_id: project.id.to_string(),
                workdir: canonical_dir.clone(),
                ephemeral: true,
                ..Default::default()
            };
            if let Ok(Json(created)) =
                super::session::create_session(State(st.clone()), Json(create_req)).await
                && let Some(info) = created.session
                && let Ok(id) = super::session::parse_session(&info.id)
            {
                sessions.insert(0, info.clone());
                initial_session_id = Some(id);
                initial_session_info = Some(info);
                initial_session_created = true;
            }
        }
    }

    let (initial_messages, has_older_messages, older_messages_cursor, initial_todos) =
        if let Some(selected) = initial_session_id {
            let projection = match initial_session_projection {
                Some(projection) => projection,
                None => st.engine.read_projection_shared(selected).await?,
            };
            let (messages, has_older, older_cursor) = super::message::tail_messages(
                selected,
                &projection.session.messages,
                request.tail_messages,
            );
            let todos =
                super::message::todo_list(projection.session.todos.as_deref().unwrap_or_default());
            (messages, has_older, older_cursor, Some(todos))
        } else {
            (Vec::new(), false, String::new(), None)
        };

    let (projects_res, permission_modes_res) = tokio::join!(
        super::project::all_project_infos(&st),
        super::catalog::permission_mode_rows(&st, &place, initial_session_id),
    );
    let projects = projects_res?;
    let active_project = match active_project_model.as_ref() {
        Some(project) => {
            let id_str = project.id.to_string();
            match projects.iter().find(|info| info.id == id_str).cloned() {
                Some(info) => Some(info),
                None => Some(super::project::project_info(&st, project, None).await?),
            }
        }
        None => None,
    };
    let permission_modes = permission_modes_res?;

    Ok(Json(pb::HydrateTuiResponse {
        location: Some(location),
        trusted: true,
        active_project,
        project_created,
        trust: trust_entries,
        bootstrap: Some(bootstrap_snapshot),
        projects,
        protocols,
        permission_modes,
        command_diagnostics,
        skill_diagnostics,
        sessions,
        initial_session: initial_session_info,
        initial_session_created,
        initial_session_resumed,
        initial_session_missing,
        initial_messages,
        has_older_messages,
        older_messages_cursor,
        initial_todos,
        tui_extensions,
        bundles,
    }))
}
