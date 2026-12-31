//! Connect the application engine to HTTP and gRPC and coordinate shutdown.
use super::{AppState, AppStateBuilder, ShutdownReason};
use crate::app::provider_control::CatalogRefresher;
use crate::app::{
    BuiltSessionEngine, PermissionsManager, PreparedServer, ProjectScopeRefresh, ProviderManager,
    config, service_storage::ServiceStorage,
};
use crate::core_kernel::CoreError;
use anyhow::Context;
use hya_domain::domain::{FinishCause, OwnerRunId, SessionId};
use hya_session::store::application::RuntimeLifecycle;
use std::sync::Arc;

#[must_use]
pub struct ServerRuntime<S> {
    built: BuiltSessionEngine<S>,
    state: AppState,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
}

impl<S: RuntimeLifecycle> ServerRuntime<S> {
    /// Attach transports to an existing application. The host chooses its
    /// updater, registry and installation capabilities during configuration.
    pub fn assemble(
        mut app: PreparedServer<S>,
        configure: impl FnOnce(AppStateBuilder) -> AppStateBuilder,
    ) -> anyhow::Result<Self>
    where
        S: Clone + Into<ServiceStorage>,
    {
        let asks = app.built.take_asks().context("asks receiver missing")?;
        let questions = app
            .built
            .take_questions()
            .context("questions receiver missing")?;
        let engine = app.built.engine();
        let refresh = app.built.catalog_refresh();
        let perms = PermissionsManager::new(engine.clone(), refresh.clone());
        let state = configure(
            AppState::builder(app.built.store().clone(), engine, app.agent)
                .with_permissions_control(Arc::new(perms))
                .with_provider_control(app.built.provider_manager())
                .with_question_requests(questions)
                .with_mcp_control(app.built.mcp_control())
                .with_agent_model_control(app.built.agent_model_control())
                .with_default_agent(app.default_agent)
                .with_pure_guidance(app.pure)
                .with_permission_requests(asks),
        )
        .build();
        // An explicit host context (including CLI overrides) takes precedence.
        state.user_settings.get_or_init(|| refresh.user_settings());
        app.built
            .attach_interactions(&state.controls, &state.handlers);
        Ok(ServerRuntime {
            built: app.built,
            state,
            pending_discovery: app.pending_discovery,
        })
    }
    pub fn owner_run_id(&self) -> Option<OwnerRunId> {
        self.built.owner_run_id()
    }
    pub fn catalog_refresh(&self) -> Arc<ProjectScopeRefresh> {
        self.built.catalog_refresh()
    }
    pub fn provider_manager(&self) -> Arc<ProviderManager> {
        self.built.provider_manager()
    }

    /// Borrow the storage selected by the embedding host.
    pub fn store(&self) -> &S {
        self.built.store()
    }
    pub fn app_state(&self) -> &AppState {
        &self.state
    }

    /// Fetch the model lists that startup queued, then keep renewing expired
    /// ones until the server drains. Only a session or turn whose model is not known
    /// yet waits for the first round.
    pub fn spawn_provider_catalog_refresh(
        &mut self,
        report_error: impl Fn(anyhow::Error) + Send + Sync + 'static,
    ) {
        let pending = std::mem::take(&mut self.pending_discovery);
        let queued = !pending.is_empty();
        let mut refresher = self.provider_manager().catalog_refresher(pending);
        let state = self.state.clone();
        let mut first = queued.then(|| StartupModels::loading(&state));
        // Only the pause ends early. Dropping a request could lose an OAuth
        // token that the provider has already rotated.
        tokio::spawn(async move {
            loop {
                match refresher.refresh_due().await {
                    Ok(true) => state.notify_catalog_updated(),
                    Ok(false) => {}
                    Err(e) => report_error(e),
                }
                first.take();
                tokio::select! {
                    () = state.stop.cancelled() => break,
                    () = state.drain_token.cancelled() => break,
                    () = tokio::time::sleep(CatalogRefresher::INTERVAL) => {}
                }
            }
        });
    }

    pub async fn resume_interrupted(&self) -> Result<Vec<SessionId>, CoreError> {
        let sessions = self.state.resume_interrupted_turns().await;
        self.built.notify_runtime_restored().await?;
        Ok(sessions)
    }

    pub async fn drain(&self, reason: ShutdownReason, on_fenced: impl FnOnce()) {
        self.state.streams().close(reason);
        self.state.begin_shutdown();
        on_fenced();
        self.built.drain(FinishCause::Shutdown).await;
        self.state.shutdown().await;
    }

    pub async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.built.finish_shutdown().await
    }
}

/// Marks startup's model discovery as running until dropped.
struct StartupModels(Arc<tokio::sync::watch::Sender<bool>>);

impl StartupModels {
    fn loading(state: &AppState) -> Self {
        state.startup_models.send_replace(true);
        Self(Arc::clone(&state.startup_models))
    }
}

impl Drop for StartupModels {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}
