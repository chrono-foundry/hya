//! `/v2` project and VCS domain: the Project registry (ADR-0024) over the
//! store's `project` tables, and git status/diff/apply.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::routing::{get, post};

use super::Json;

use crate::server::ServerState;
use crate::store::Project;
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::ProjectId;

use super::{V2Error, scope_directory};

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/v2/projects", get(list_projects).post(create_project))
        .route(
            "/v2/projects/trust",
            get(get_project_trust).put(set_project_trust),
        )
        .route("/v2/projects/current", get(current_project))
        .route("/v2/projects/resolve", get(resolve_project))
        .route("/v2/projects/ensure", post(ensure_project))
        .route(
            "/v2/projects/{project}",
            get(get_project)
                .patch(update_project)
                .delete(delete_project),
        )
        .route(
            "/v2/projects/{project}/directories",
            get(list_project_directories),
        )
        .route("/v2/projects/{project}/init-git", post(init_project_git))
        .route("/v2/vcs", get(get_vcs_status))
        .route("/v2/vcs/diff", get(get_vcs_diff))
        .route("/v2/vcs/apply", post(apply_patch))
}

/// Parse a wire Project id; a malformed one is `invalid_argument`.
pub(crate) fn parse_project(id: &str) -> Result<ProjectId, V2Error> {
    id.parse::<ProjectId>()
        .map_err(|_| V2Error::invalid_argument(format!("invalid project id: {id}")))
}

/// Load one Project; `not_found` when it does not exist.
pub(crate) async fn load_project(st: &ServerState, id: ProjectId) -> Result<Project, V2Error> {
    st.engine
        .store()
        .get_project(id)
        .await?
        .ok_or_else(|| V2Error::not_found(format!("project not found: {id}")))
}

/// Wire view of a Project; reads its session count unless given.
pub(crate) async fn project_info(
    st: &ServerState,
    project: &Project,
    session_count: Option<u64>,
) -> Result<pb::ProjectInfo, V2Error> {
    let session_count = match session_count {
        Some(count) => count,
        None => st.engine.store().project_session_count(project.id).await?,
    };
    Ok(pb::ProjectInfo {
        id: project.id.to_string(),
        name: project.name.clone(),
        roots: project.roots.clone(),
        created_at: super::convert::timestamp(project.created_at_ms),
        updated_at: super::convert::timestamp(project.updated_at_ms),
        session_count: u32::try_from(session_count).unwrap_or(u32::MAX),
        busy: crate::server::session_list::project_busy(st, project.id).await?,
    })
}

/// `EnsureProjectForPath`: the Project whose root contains `path` (longest
/// root wins), else a new one named after `path`'s last component with
/// `path` as its only root. Returns the Project and whether it was created.
/// [`crate::store::SessionStore::ensure_project_for_path`] resolves and creates
/// in one `BEGIN IMMEDIATE` transaction, so concurrent callers for one
/// directory always converge on exactly one Project without a process-wide
/// lock here.
pub(crate) async fn ensure_project_for_path(
    st: &ServerState,
    path: &str,
) -> Result<(Project, bool), V2Error> {
    let path = canonical_workdir(path)?;
    check_trust(st, &path)?;
    let store = st.engine.store();
    if let Some(project) =
        crate::engine::catalog_scope::resolve_project(store, Path::new(&path)).await?
    {
        check_placement(st, &path, &project.roots)?;
        return Ok((project, false));
    }
    let (project, created) = store.ensure_project_for_path(&path).await?;
    // The transactional ensure may find a Project registered after resolution.
    check_placement(st, &path, &project.roots)?;
    if created {
        st.notify_projects_updated();
    }
    Ok((project, created))
}

/// All non-archived projects in wire form, most recently updated first.
pub(crate) async fn all_project_infos(st: &ServerState) -> Result<Vec<pb::ProjectInfo>, V2Error> {
    let summaries = st.engine.store().list_projects().await?;
    let mut infos = Vec::with_capacity(summaries.len());
    for summary in &summaries {
        infos.push(project_info(st, &summary.project, Some(summary.session_count)).await?);
    }
    Ok(infos)
}

async fn list_projects(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListProjectsResponse>, V2Error> {
    let request: pb::ListProjectsRequest = super::query_request(&[], &query)?;
    let infos = all_project_infos(&st).await?;
    let (projects, page) = super::catalog::paginate(infos, &request.page)?;
    Ok(Json(pb::ListProjectsResponse {
        projects,
        page: Some(page),
    }))
}

async fn current_project(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ProjectInfo>, V2Error> {
    let request: pb::GetCurrentProjectRequest = super::query_request(&[], &query)?;
    let scope = scope_directory(&request.directory)?;
    let project = crate::engine::catalog_scope::resolve_project(st.engine.store(), &scope)
        .await?
        .ok_or_else(|| V2Error::not_found(format!("no project contains {}", scope.display())))?;
    Ok(Json(project_info(&st, &project, None).await?))
}

async fn resolve_project(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ResolveProjectResponse>, V2Error> {
    let request: pb::ResolveProjectRequest = super::query_request(&[], &query)?;
    let path = canonical_workdir(request.path.trim())?;
    let project =
        match crate::engine::catalog_scope::resolve_project(st.engine.store(), Path::new(&path))
            .await?
        {
            Some(project) => Some(project_info(&st, &project, None).await?),
            None => None,
        };
    Ok(Json(pb::ResolveProjectResponse { project }))
}

async fn ensure_project(
    State(st): State<ServerState>,
    Json(request): Json<pb::EnsureProjectForPathRequest>,
) -> Result<Json<pb::EnsureProjectForPathResponse>, V2Error> {
    let (project, created) = ensure_project_for_path(&st, &request.path).await?;
    Ok(Json(pb::EnsureProjectForPathResponse {
        project: Some(project_info(&st, &project, None).await?),
        created,
    }))
}

async fn create_project(
    State(st): State<ServerState>,
    Json(request): Json<pb::CreateProjectRequest>,
) -> Result<Json<pb::ProjectInfo>, V2Error> {
    let project = st
        .engine
        .store()
        .create_project(&request.name, &request.roots)
        .await?;
    st.notify_projects_updated();
    Ok(Json(project_info(&st, &project, Some(0)).await?))
}

async fn get_project(
    State(st): State<ServerState>,
    AxumPath(project): AxumPath<String>,
) -> Result<Json<pb::ProjectInfo>, V2Error> {
    let project = load_project(&st, parse_project(&project)?).await?;
    Ok(Json(project_info(&st, &project, None).await?))
}

async fn update_project(
    State(st): State<ServerState>,
    AxumPath(project): AxumPath<String>,
    Json(request): Json<pb::UpdateProjectRequest>,
) -> Result<Json<pb::ProjectInfo>, V2Error> {
    let id = parse_project(&project)?;
    // Empty `roots` keeps the current roots (a Project always has one).
    let roots = (!request.roots.is_empty()).then_some(request.roots.as_slice());
    let previous_roots = match roots {
        Some(_) => Some(load_project(&st, id).await?.roots),
        None => None,
    };
    let project = st
        .engine
        .store()
        .update_project(id, request.name.as_deref(), roots)
        .await?;
    if request.name.is_some() || roots.is_some() {
        st.notify_projects_updated();
    }
    // New roots change the Project's catalog (skills, commands, bundles,
    // plugins): drop its scope, which emits one `catalogUpdated {projectId}`.
    if previous_roots.is_some_and(|previous| previous != project.roots) {
        st.engine.invalidate_catalog_scope(id);
    }
    Ok(Json(project_info(&st, &project, None).await?))
}

async fn delete_project(
    State(st): State<ServerState>,
    AxumPath(project): AxumPath<String>,
) -> Result<Json<pb::DeleteProjectResponse>, V2Error> {
    let id = parse_project(&project)?;
    if !st.engine.store().delete_project(id).await? {
        return Err(V2Error::not_found(format!("project not found: {id}")));
    }
    st.notify_projects_updated();
    // Its directories fall back to plain-directory catalogs.
    st.engine.invalidate_catalog_scope(id);
    Ok(Json(pb::DeleteProjectResponse {}))
}

async fn list_project_directories(
    State(st): State<ServerState>,
    AxumPath(project): AxumPath<String>,
) -> Result<Json<pb::ListProjectDirectoriesResponse>, V2Error> {
    let project = load_project(&st, parse_project(&project)?).await?;
    Ok(Json(pb::ListProjectDirectoriesResponse {
        directories: project.roots,
    }))
}

async fn init_project_git(
    State(st): State<ServerState>,
    AxumPath(project): AxumPath<String>,
) -> Result<Json<pb::InitProjectGitResponse>, V2Error> {
    let project = load_project(&st, parse_project(&project)?).await?;
    let Some(workdir) = project.roots.first().map(PathBuf::from) else {
        return Err(V2Error::internal("project has no roots"));
    };
    if crate::server::support::git::is_repo(&workdir) {
        return Ok(Json(pb::InitProjectGitResponse { initialized: false }));
    }
    let output = tokio::process::Command::new("git")
        .arg("init")
        .current_dir(&workdir)
        .output()
        .await
        .map_err(|error| V2Error::internal(error.to_string()))?;
    if !output.status.success() {
        return Err(V2Error::internal(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(Json(pb::InitProjectGitResponse { initialized: true }))
}

async fn get_vcs_status(
    State(_st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::VcsStatus>, V2Error> {
    let request: pb::GetVcsStatusRequest = super::query_request(&[], &query)?;
    let workdir = scope_directory(&request.directory)?;
    // Git helpers wait for child processes and may read file contents. Keep the
    // entire snapshot off the async executor so unrelated startup RPCs can run.
    let snapshot = tokio::task::spawn_blocking(move || vcs_status(&workdir))
        .await
        .map_err(|error| V2Error::internal(format!("read VCS status: {error}")))??;
    Ok(Json(snapshot))
}

fn vcs_status(workdir: &std::path::Path) -> Result<pb::VcsStatus, V2Error> {
    let branch = crate::server::support::git::branch(workdir);
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(workdir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_default();
    let files = if crate::server::support::git::is_repo(workdir) {
        crate::server::support::git::status(workdir)?
    } else {
        Vec::new()
    };
    let dirty = files.len() as u32;
    let mapped = files
        .iter()
        .map(|file| pb::VcsFileChange {
            path: serde_json::to_value(file)
                .ok()
                .and_then(|value| {
                    value
                        .get("path")
                        .or_else(|| value.get("file"))
                        .and_then(|v| v.as_str().map(str::to_owned))
                })
                .unwrap_or_default(),
            status: file_status(file),
        })
        .collect();
    Ok(pb::VcsStatus {
        branch: branch.unwrap_or_default(),
        head,
        dirty,
        ahead: 0,
        behind: 0,
        files: mapped,
    })
}

fn file_status(file: &crate::server::support::git::FileStatus) -> i32 {
    let value = serde_json::to_value(file).unwrap_or(serde_json::Value::Null);
    match value
        .get("status")
        .or_else(|| value.get("state"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
    {
        "added" => pb::VcsFileStatus::Added as i32,
        "deleted" => pb::VcsFileStatus::Deleted as i32,
        "renamed" => pb::VcsFileStatus::Renamed as i32,
        "untracked" => pb::VcsFileStatus::Untracked as i32,
        _ => pb::VcsFileStatus::Modified as i32,
    }
}

async fn get_vcs_diff(
    State(_st): State<ServerState>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Json<pb::GetVcsDiffResponse>, V2Error> {
    let request: pb::GetVcsDiffRequest =
        super::query_request_pairs(&[], query.iter().map(|(k, v)| (k, v)), &["paths"])?;
    let workdir = scope_directory(&request.directory)?;
    let paths = diff_paths(&request.paths)?;
    // `raw` is accepted and ignored: the diff is always git's unified patch.
    let diff = if crate::server::support::git::is_repo(&workdir) {
        crate::server::support::git::raw_diff(&workdir, &paths)?
    } else {
        String::new()
    };
    Ok(Json(pb::GetVcsDiffResponse { diff }))
}

/// Validate `GetVcsDiff.paths`: relative paths inside the scope directory.
/// Empty entries are dropped; an empty result diffs everything.
fn diff_paths(paths: &[String]) -> Result<Vec<String>, V2Error> {
    let mut out = Vec::new();
    for path in paths
        .iter()
        .map(|path| path.trim())
        .filter(|p| !p.is_empty())
    {
        let escapes = std::path::Path::new(path).components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        });
        if escapes {
            return Err(V2Error::invalid_argument(format!(
                "diff path must be relative to the repository: {path}"
            )));
        }
        out.push(path.to_owned());
    }
    Ok(out)
}

async fn apply_patch(
    State(_st): State<ServerState>,
    Json(request): Json<pb::ApplyPatchRequest>,
) -> Result<Json<pb::ApplyPatchResponse>, V2Error> {
    let workdir = scope_directory(&request.directory)?;
    if !crate::server::support::git::is_repo(&workdir) {
        return Err(V2Error::invalid_argument(
            "patch cannot be applied: the directory is not a git repository",
        ));
    }
    match crate::server::support::git::apply_patch(&workdir, &request.patch) {
        Ok(()) => Ok(Json(pb::ApplyPatchResponse {
            applied: true,
            summary: String::new(),
        })),
        Err(_) => Err(V2Error::new(
            hya_api::error::Code::Conflict,
            "patch cannot be applied to the current working tree",
        )),
    }
}

pub(super) fn canonical_workdir(path: &str) -> Result<String, V2Error> {
    let path = crate::store::normalize_project_path(path)?;
    crate::engine::catalog_scope::canonical_project_path(Path::new(&path))
        .map_err(|error| V2Error::invalid_argument(format!("resolve {path}: {error}")))?
        .into_os_string()
        .into_string()
        .map_err(|_| V2Error::invalid_argument("workdir must be UTF-8"))
}

pub(super) fn check_placement(
    st: &ServerState,
    workdir: &str,
    roots: &[String],
) -> Result<(), V2Error> {
    check_trust(st, workdir)?;
    for root in roots.iter().filter(|root| root.as_str() != workdir) {
        check_trust(st, root)?;
    }
    Ok(())
}

pub(super) fn check_trust(st: &ServerState, path: &str) -> Result<(), V2Error> {
    if let Some(control) = &st.permissions_control
        && control
            .get_project_trust(Path::new(path))
            .map_err(V2Error::internal)?
            .trust
            == Some(crate::tool::ProjectTrust::None)
    {
        return Err(V2Error::new(
            hya_api::error::Code::ProjectUntrusted,
            "project trust is set to none; run `hya trust <path> limited|all` to allow opening",
        ));
    }
    Ok(())
}

/// Inspect recorded trust for `path` when permissions control is configured.
pub(crate) fn project_trust_view(
    st: &ServerState,
    path: &str,
) -> Result<Option<pb::GetProjectTrustResponse>, V2Error> {
    let Some(control) = &st.permissions_control else {
        return Ok(None);
    };
    let path = crate::store::normalize_project_path(path)?;
    let view = control
        .get_project_trust(Path::new(&path))
        .map_err(V2Error::internal)?;
    Ok(Some(pb::GetProjectTrustResponse {
        canonical_path: view.canonical_path.to_string_lossy().into_owned(),
        trust: view.trust.map_or("", |trust| trust.as_str()).to_owned(),
        detected_artifacts: view.detected_artifacts,
    }))
}

async fn get_project_trust(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::GetProjectTrustResponse>, V2Error> {
    let request: pb::GetProjectTrustRequest = super::query_request(&[], &query)?;
    let path = crate::store::normalize_project_path(&request.path)?;
    let view = trust_control(&st)?
        .get_project_trust(Path::new(&path))
        .map_err(V2Error::internal)?;
    Ok(Json(pb::GetProjectTrustResponse {
        canonical_path: view.canonical_path.to_string_lossy().into_owned(),
        trust: view.trust.map_or("", |trust| trust.as_str()).to_owned(),
        detected_artifacts: view.detected_artifacts,
    }))
}

async fn set_project_trust(
    State(st): State<ServerState>,
    Json(request): Json<pb::SetProjectTrustRequest>,
) -> Result<Json<pb::SetProjectTrustResponse>, V2Error> {
    let path = crate::store::normalize_project_path(&request.path)?;
    let trust = crate::tool::ProjectTrust::parse(&request.trust)
        .ok_or_else(|| V2Error::invalid_argument("trust must be none, limited, or all"))?;
    let canonical_path = trust_control(&st)?
        .set_project_trust(Path::new(&path), trust)
        .await
        .map_err(V2Error::internal)?;
    st.notify_catalog_updated();
    Ok(Json(pb::SetProjectTrustResponse {
        canonical_path: canonical_path.to_string_lossy().into_owned(),
        trust: trust.as_str().to_owned(),
    }))
}

fn trust_control(st: &ServerState) -> Result<&dyn crate::server::PermissionsControl, V2Error> {
    st.permissions_control.as_deref().ok_or_else(|| {
        V2Error::new(
            hya_api::error::Code::Unavailable,
            "permissions control is unavailable",
        )
    })
}
