use super::SessionEngine;
use crate::tool::GrantScope;
use hya_native_v3_wire::domain::{Projection, SessionId, SessionKind};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct SessionWorkspace {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) grant_scope: GrantScope,
}

impl SessionEngine {
    pub(crate) async fn session_workspace(
        &self,
        session: SessionId,
        proj: &Projection,
        workdir: &Path,
    ) -> SessionWorkspace {
        let narrow = || SessionWorkspace {
            roots: vec![workdir.to_path_buf()],
            grant_scope: GrantScope::Session(session),
        };
        let (SessionKind::Project, Some(project)) = (proj.session.kind, proj.session.project)
        else {
            return narrow();
        };
        match self.store.get_project(project).await {
            Ok(Some(found)) => SessionWorkspace {
                roots: merge_roots(workdir, &found.roots),
                grant_scope: GrantScope::Project(project.to_string()),
            },
            Ok(None) => {
                tracing::warn!(%session, %project, "session project was deleted; scoping the turn to its workdir");
                narrow()
            }
            Err(error) => {
                tracing::warn!(%session, %project, %error, "reading the session project failed; scoping the turn to its workdir");
                narrow()
            }
        }
    }
}

fn merge_roots(workdir: &Path, roots: &[String]) -> Vec<PathBuf> {
    let mut merged = Vec::with_capacity(roots.len() + 1);
    if !roots.iter().any(|r| workdir.starts_with(Path::new(r))) {
        merged.push(workdir.to_path_buf());
    }
    for r in roots.iter().map(PathBuf::from) {
        if !merged.contains(&r) {
            merged.push(r);
        }
    }
    merged
}
