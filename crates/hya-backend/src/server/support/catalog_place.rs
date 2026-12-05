//! Where a catalog read looks: the catalog scope (`Global`, a plain
//! `Directory`, or a registered `Project` with its roots) plus the
//! directory the read is for.
//!
//! One value drives every catalog tier of a read so they cannot disagree:
//! the runtime binding (agents, bundle overlay) binds the scope, and the
//! inert disk tiers (skills, commands) look in the directory first, then in
//! each Project root in order — the first definition of a name wins.

use std::path::{Path, PathBuf};

use crate::core_kernel::CoreError;
use crate::engine::{CatalogScope, TurnBinding};
use hya_native_v3_wire::domain::SessionId;

use crate::server::ServerState;

#[derive(Clone)]
pub(crate) struct CatalogPlace {
    scope: CatalogScope,
    workdir: Option<PathBuf>,
    trusted_roots: Option<Vec<PathBuf>>,
    binding: Option<TurnBinding>,
}

impl CatalogPlace {
    /// The global (project-less) view: no directory, no Project.
    pub(crate) fn global() -> Self {
        Self {
            scope: CatalogScope::Global,
            workdir: None,
            trusted_roots: None,
            binding: None,
        }
    }

    /// The place of a catalog read for `directory`: its Project when it lies
    /// inside one, else the plain directory; no directory is global.
    pub(crate) async fn for_directory(
        st: &ServerState,
        directory: Option<PathBuf>,
    ) -> Result<Self, CoreError> {
        let scope = st
            .engine
            .catalog_scope_for_directory(directory.as_deref())
            .await?;
        Ok(match scope {
            CatalogScope::Global => Self::global(),
            scope => Self {
                scope,
                workdir: directory,
                trusted_roots: None,
                binding: None,
            },
        })
    }

    /// The place `session`'s turns see: its catalog scope and its workdir.
    pub(crate) async fn for_session(
        st: &ServerState,
        session: SessionId,
    ) -> Result<Self, CoreError> {
        Ok(Self::from_binding(
            st,
            st.engine.acquire_session_catalog(session).await?,
        ))
    }

    pub(crate) fn from_binding(st: &ServerState, binding: TurnBinding) -> Self {
        Self {
            scope: binding.scope().clone(),
            workdir: Some(binding.workdir().to_path_buf()),
            trusted_roots: Self::trusted_roots(st, &binding),
            binding: Some(binding),
        }
    }

    fn trusted_roots(st: &ServerState, binding: &TurnBinding) -> Option<Vec<PathBuf>> {
        match binding.trusted_skill_roots() {
            Some(roots) => Some(roots.to_vec()),
            None if st.permissions_control.is_some() => Some(Vec::new()),
            None => None,
        }
    }

    /// A plain directory (no Project), for unit tests.
    #[cfg(test)]
    pub(crate) fn directory_for_tests(dir: &str) -> Self {
        Self {
            scope: CatalogScope::Directory(PathBuf::from(dir)),
            workdir: Some(PathBuf::from(dir)),
            trusted_roots: None,
            binding: None,
        }
    }

    pub(crate) fn scope(&self) -> &CatalogScope {
        &self.scope
    }

    /// The directory the read is for; `None` for the global view.
    pub(crate) fn workdir(&self) -> Option<&Path> {
        self.workdir.as_deref()
    }

    /// The Project's roots in order; empty outside a Project.
    pub(crate) fn roots(&self) -> &[PathBuf] {
        self.scope.project_roots()
    }

    /// Refresh authorization before any catalog tier reads repository files.
    pub(crate) async fn with_trust(mut self, st: &ServerState) -> Result<Self, CoreError> {
        if self.workdir.is_some() {
            let binding = self.bind(st).await?;
            self.trusted_roots = Self::trusted_roots(st, &binding);
            self.binding = Some(binding);
        }
        Ok(self)
    }

    pub(crate) fn inert_workdir_and_roots(&self) -> (Option<&Path>, &[PathBuf]) {
        match &self.trusted_roots {
            Some(roots) => (
                self.workdir().filter(|dir| {
                    crate::engine::catalog_scope::trusted_workdir(dir, self.scope.roots(), roots)
                }),
                roots,
            ),
            None => (self.workdir(), self.roots()),
        }
    }

    /// The authorized directories of the inert disk tiers in precedence order.
    pub(crate) fn dirs(&self) -> Vec<&Path> {
        let (workdir, roots) = self.inert_workdir_and_roots();
        crate::engine::catalog_scope::inert_catalog_dirs(workdir, roots)
    }

    /// Refresh the bundle catalogs of this place now and bind the result,
    /// reporting refresh failures instead of failing
    /// ([`crate::engine::SessionEngine::refresh_bundles`]).
    pub(crate) async fn refresh_bundles(
        &self,
        st: &ServerState,
    ) -> Result<crate::engine::BundleRefresh, CoreError> {
        st.engine
            .refresh_bundles(&self.scope, self.workdir().unwrap_or(Path::new("")))
            .await
    }

    /// Bind the runtime of this place (agents, the scope's bundle overlay).
    pub(crate) async fn bind(&self, st: &ServerState) -> Result<TurnBinding, CoreError> {
        if let Some(binding) = &self.binding {
            return Ok(binding.clone());
        }
        st.engine
            .bind_scope_runtime(&self.scope, self.workdir().unwrap_or(Path::new("")))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirs_put_the_workdir_first_then_each_root_once() {
        let place = CatalogPlace {
            scope: CatalogScope::Project {
                id: hya_native_v3_wire::domain::ProjectId::new(),
                roots: vec![PathBuf::from("/a"), PathBuf::from("/b")],
            },
            workdir: Some(PathBuf::from("/b")),
            trusted_roots: None,
            binding: None,
        };
        assert_eq!(place.dirs(), vec![Path::new("/b"), Path::new("/a")]);
        assert!(CatalogPlace::global().dirs().is_empty());
    }
}
