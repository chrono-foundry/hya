//! Runtime composition for headless CLI commands.

use anyhow::Context as _;
use hya_app::BuiltSessionEngine;
use hya_engine::{AgentSpec, CreateSession};
use hya_proto::SessionId;
use hya_store::SessionStore;

pub(crate) struct StartedEngine {
    pub(crate) built: BuiltSessionEngine,
    pub(crate) agent: AgentSpec,
    pub(crate) default_agent: Option<String>,
}

pub(crate) async fn start(
    store: SessionStore,
    model: Option<String>,
    yolo: bool,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
) -> anyhow::Result<StartedEngine> {
    let exit_store = store.clone();
    if let Err(error) = crate::first_run_config_bootstrap(false) {
        exit_store
            .drain_and_report_exit(hya_store::EXIT_DRAIN_TIMEOUT)
            .await;
        return Err(error);
    }
    let runtime = match hya_app::resolve_runtime(
        model,
        hya_app::RuntimeFlags {
            bare,
            bundles,
            pure,
        },
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            exit_store
                .drain_and_report_exit(hya_store::EXIT_DRAIN_TIMEOUT)
                .await;
            return Err(error);
        }
    };
    hya_app::startup_trace::mark("runtime_resolved", None);
    start_with(store, runtime, yolo, true).await
}

/// [`start`] on an already resolved runtime configuration; `project_plugins`
/// false loads no `<root>/.hya/plugins` manifests.
async fn start_with(
    store: SessionStore,
    runtime: hya_app::RuntimeConfig,
    yolo: bool,
    project_plugins: bool,
) -> anyhow::Result<StartedEngine> {
    let exit_store = store.clone();
    let runtime = runtime.with_yolo(yolo);
    let agent = match hya_app::agent_for_runtime(&runtime, None) {
        Ok(agent) => agent,
        Err(error) => {
            exit_store
                .drain_and_report_exit(hya_store::EXIT_DRAIN_TIMEOUT)
                .await;
            return Err(error);
        }
    };
    let tool_config = (runtime.permission, runtime.settings);
    let built_res = if runtime.pure {
        hya_app::build_session_engine_pure(
            store,
            runtime.router,
            &agent,
            runtime.mcp,
            runtime.plugins,
            tool_config,
        )
        .await
    } else if !project_plugins {
        hya_app::build_session_engine_without_project_plugins(
            store,
            runtime.router,
            &agent,
            runtime.mcp,
            runtime.plugins,
            tool_config,
        )
        .await
    } else {
        hya_app::build_session_engine(
            store,
            runtime.router,
            &agent,
            runtime.mcp,
            runtime.plugins,
            tool_config,
        )
        .await
    };
    let built = match built_res {
        Ok(built) => built,
        Err(error) => {
            exit_store
                .drain_and_report_exit(hya_store::EXIT_DRAIN_TIMEOUT)
                .await;
            return Err(error);
        }
    };
    Ok(StartedEngine {
        built,
        agent,
        default_agent: runtime.default_agent,
    })
}

/// A headless runtime whose permission asks and questions are rejected,
/// before or without a session.
pub(crate) struct HeadlessRuntime {
    pub(crate) built: BuiltSessionEngine,
    pub(crate) agent: AgentSpec,
    default_agent: Option<String>,
    explicit_model: bool,
    responder: RejectResponder,
    /// The session a headless run holds (`run.headless` start), ended at shutdown.
    session: Option<SessionId>,
}

impl HeadlessRuntime {
    pub(crate) async fn start(
        store: SessionStore,
        model: Option<String>,
        yolo: bool,
        bare: bool,
        bundles: Option<String>,
        pure: bool,
    ) -> anyhow::Result<Self> {
        let explicit_model = model.is_some();
        Self::from_started(
            start(store, model, yolo, bare, bundles, pure).await?,
            explicit_model,
        )
        .await
    }

    /// A runtime on the offline provider that reads no `config.yaml`
    /// providers, MCP servers, or plugins, loads no project plugins or provider
    /// cdylibs, honors `bundles.builtin`, and writes no config file.
    pub(crate) async fn start_offline(
        store: SessionStore,
        model: Option<String>,
        bare: bool,
        bundles: Option<String>,
        pure: bool,
    ) -> anyhow::Result<Self> {
        let explicit_model = model.is_some();
        let selection = hya_app::builtin_selection_for(bare, bundles.as_deref())?;
        let kinds = std::sync::Arc::new(hya_provider::ProviderKinds::core());
        let mut runtime = hya_app::offline_runtime(model, false, kinds)
            .with_active_permissions()?
            .with_flags(hya_app::RuntimeFlags {
                bare,
                bundles,
                pure,
            });
        runtime.settings.set_builtin_bundles(selection);
        Self::from_started(
            start_with(store, runtime, false, false).await?,
            explicit_model,
        )
        .await
    }

    async fn from_started(started: StartedEngine, explicit_model: bool) -> anyhow::Result<Self> {
        let StartedEngine {
            mut built,
            agent,
            default_agent,
        } = started;
        let responder = match built.take_asks().context("asks receiver missing") {
            Ok(asks) => RejectResponder(hya_app::permission::spawn_reject_responder(asks)),
            Err(error) => {
                shutdown(&mut built).await?;
                return Err(error);
            }
        };
        let _ = built.take_questions();
        Ok(Self {
            built,
            agent,
            default_agent,
            explicit_model,
            responder,
            session: None,
        })
    }

    /// Check that `session` exists (`<command> Session … was not found`), or
    /// create a root session in the agent's directory, and recover its tree.
    pub(crate) async fn open_session(
        &mut self,
        session: Option<SessionId>,
        command: &str,
    ) -> anyhow::Result<SessionId> {
        let engine = self.built.engine();
        let session = if let Some(session) = session {
            let projection = engine.read_projection_shared(session).await?;
            anyhow::ensure!(
                projection.session.id.is_some(),
                "{command} Session `{session}` was not found"
            );
            let (scope, workdir) = engine.catalog_place_for_session(session).await?;
            engine.validate_scope_trust(&workdir, scope.roots())?;
            session
        } else {
            let agent = &mut self.agent;
            agent.workdir = hya_engine::catalog_scope::canonical_project_path(&agent.workdir)?;
            engine.validate_scope_trust(&agent.workdir, &[])?;
            let store = engine.store();
            // Ensure before resolving agent/model so new Projects get their catalog.
            let project =
                match hya_engine::catalog_scope::resolve_project(store, &agent.workdir).await? {
                    Some(project) => project,
                    None => {
                        store
                            .ensure_project_for_path(&agent.workdir.to_string_lossy())
                            .await?
                            .0
                    }
                };
            let roots = project
                .roots
                .into_iter()
                .map(Into::into)
                .collect::<Vec<_>>();
            engine.validate_scope_trust(&agent.workdir, &roots)?;
            agent.name = hya_app::resolve_headless_agent_name(
                &engine,
                &agent.workdir,
                None,
                self.default_agent.as_deref(),
            )
            .await
            .context("resolve default agent")?;
            let model = if self.explicit_model {
                agent.model.clone()
            } else {
                self.built
                    .effective_root_model(agent, &agent.workdir)
                    .await?
            };
            engine
                .create(CreateSession {
                    parent: None,
                    agent: agent.name.clone(),
                    model,
                    workdir: agent.workdir.to_string_lossy().into_owned(),
                    project: Some(project.id),
                    kind: hya_proto::SessionKind::Project,
                })
                .await
                .context("create session")?
        };
        // A headless run drives its root itself: bundles hold back autonomous
        // root turns before recovered work starts at `runtime.restored`.
        engine
            .headless_run_lines(session, hya_runtime_abi::HeadlessRunPhase::Start)
            .await;
        self.session = Some(session);
        engine
            .notify_runtime_restored()
            .await
            .context("start recovered work")?;
        Ok(session)
    }

    /// Stop permission intake before awaiting every runtime child.
    pub(crate) async fn shutdown(&mut self) -> anyhow::Result<()> {
        self.responder.0.abort();
        if let Some(session) = self.session.take() {
            end_headless_run(&self.built, session).await;
        }
        shutdown(&mut self.built).await
    }
}

pub(crate) struct HeadlessSession {
    pub(crate) built: BuiltSessionEngine,
    pub(crate) agent: AgentSpec,
    pub(crate) session: SessionId,
    responder: RejectResponder,
}

struct RejectResponder(tokio::task::JoinHandle<()>);

impl Drop for RejectResponder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl HeadlessSession {
    pub(crate) async fn run<T>(
        mut self,
        command: impl std::ops::AsyncFnOnce(&mut Self) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let result = command(&mut self).await;
        let shutdown = self.shutdown().await;
        let output = result?;
        shutdown?;
        Ok(output)
    }

    /// Stop permission intake before awaiting every runtime child, on both
    /// successful and failed headless commands.
    pub(crate) async fn shutdown(&mut self) -> anyhow::Result<()> {
        self.responder.0.abort();
        end_headless_run(&self.built, self.session).await;
        shutdown(&mut self.built).await
    }

    /// A [`HeadlessRuntime`] with [`HeadlessRuntime::open_session`]: a new
    /// root session, or the existing `session` reopened.
    pub(crate) async fn start(
        store: SessionStore,
        model: Option<String>,
        yolo: bool,
        bare: bool,
        bundles: Option<String>,
        pure: bool,
        session: Option<SessionId>,
    ) -> anyhow::Result<Self> {
        let mut runtime = HeadlessRuntime::start(store, model, yolo, bare, bundles, pure).await?;
        let session = match runtime.open_session(session, "headless").await {
            Ok(session) => session,
            Err(error) => {
                runtime.shutdown().await?;
                return Err(error);
            }
        };
        let HeadlessRuntime {
            built,
            agent,
            responder,
            ..
        } = runtime;
        Ok(Self {
            built,
            agent,
            session,
            responder,
        })
    }
}

async fn end_headless_run(built: &BuiltSessionEngine, session: SessionId) {
    built
        .engine()
        .headless_run_lines(session, hya_runtime_abi::HeadlessRunPhase::End)
        .await;
}

async fn shutdown(built: &mut BuiltSessionEngine) -> anyhow::Result<()> {
    built.shutdown().await.context("shutdown headless runtime")
}

pub(crate) fn apply_trust_override(cli: &crate::Cli) -> hya_app::config::ProjectTrustStatus {
    let trust = cli
        .trust
        .as_deref()
        .and_then(hya_app::config::ProjectTrust::parse);
    hya_app::config::set_cli_trust_override(trust);
    trust
}

pub(crate) fn preflight_project_trust(cli: &crate::Cli) -> anyhow::Result<()> {
    crate::permissions_cmd::preflight(&std::env::current_dir()?, apply_trust_override(cli))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn headless_command_errors_still_stop_the_responder_and_runtime() -> anyhow::Result<()> {
        hya_bundle_tooling::install_source_preparer();
        if std::env::var_os("HYA_TEST_SHUTDOWN_CHILD").is_none() {
            let root =
                std::env::temp_dir().join(format!("hya-headless-shutdown-{}", std::process::id()));
            std::fs::create_dir_all(&root)?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "startup::tests::headless_command_errors_still_stop_the_responder_and_runtime",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env(
                    "HYA_PREBUILT_BUNDLES_DIR",
                    std::env::var_os("HYA_PREBUILT_BUNDLES_DIR").unwrap_or_default(),
                )
                .env("HOME", &root)
                .env("HYA_HOME", root.join("hya"))
                .env("HYA_TEST_SHUTDOWN_CHILD", "1")
                .current_dir(&root)
                .output()?;
            std::fs::remove_dir_all(&root)?;
            anyhow::ensure!(
                output.status.success(),
                "shutdown child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let headless = super::HeadlessSession::start(
            hya_store::SessionStore::connect_memory().await?,
            Some("hya/offline".into()),
            false,
            false,
            None,
            true,
            None,
        )
        .await?;
        let responder = headless.responder.0.abort_handle();
        let engine = headless.built.engine();
        let error = headless
            .run(async |_| -> anyhow::Result<()> { anyhow::bail!("command failed") })
            .await;
        assert_eq!(
            error.err().map(|error| error.to_string()).as_deref(),
            Some("command failed")
        );
        assert!(
            responder.is_finished(),
            "responder must be stopped before cleanup returns"
        );
        assert!(
            engine.draining().is_some(),
            "runtime must have drained despite the command error"
        );
        Ok(())
    }

    #[tokio::test]
    async fn o1_headless_start_recovers_crashed_members_without_root_turns() -> anyhow::Result<()> {
        hya_bundle_tooling::install_source_preparer();
        use hya_proto::{Role, SessionId};
        let test = "startup::tests::o1_headless_start_recovers_crashed_members_without_root_turns";
        let mode = std::env::var("HYA_TEST_RECOVERY_CHILD").unwrap_or_default();
        if mode.is_empty() {
            let dir =
                std::env::temp_dir().join(format!("hya-headless-recovery-{}", SessionId::new()));
            std::fs::create_dir_all(&dir)?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", test, "--nocapture"])
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env(
                    "HYA_PREBUILT_BUNDLES_DIR",
                    std::env::var_os("HYA_PREBUILT_BUNDLES_DIR").unwrap_or_default(),
                )
                .env("HOME", &dir)
                .env("HYA_HOME", dir.join("hya"))
                .env("HYA_TEST_RECOVERY_CHILD", "run")
                .current_dir(&dir)
                .output()?;
            std::fs::remove_dir_all(dir)?;
            anyhow::ensure!(
                output.status.success(),
                "headless recovery failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        if mode == "run" {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", test, "--nocapture"])
                .env("HYA_TEST_RECOVERY_CHILD", "seed")
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "crash seed failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let store = hya_store::SessionStore::connect("events.db").await?;
        let session = if mode == "run" {
            Some(std::fs::read_to_string("root.id")?.parse::<SessionId>()?)
        } else {
            None
        };
        let headless = super::HeadlessSession::start(
            store,
            Some("hya/offline".into()),
            true,
            false,
            None,
            true,
            session,
        )
        .await?;
        let engine = headless.built.engine();
        if mode == "seed" {
            let reply = headless
                .built
                .host_runtime()
                .extension_registry()
                .invoke_bundle_api(hya_runtime_abi::BundleApiInvocation {
                    bundle: "hya/multi-agent".into(),
                    method: hya_bundle::ApiMethod::Post,
                    session: Some(headless.session),
                    path: "/members/spawn".into(),
                    query: Default::default(),
                    body: serde_json::json!({
                        "caller": headless.agent.name,
                        "agent": "hya-scout",
                        "label": "parked",
                    }),
                })
                .await?;
            anyhow::ensure!(reply.status == 200, "spawn failed: {}", reply.body);
            let handle = reply.body["handle"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("spawn reply without a handle"))?
                .to_owned();
            for target in [handle, "main".into()] {
                engine
                    .store()
                    .append_event(
                        headless.session,
                        &hya_proto::Event::Extension {
                            session: headless.session,
                            bundle: "hya/agent-channels".into(),
                            kind: "mail_sent".into(),
                            payload: serde_json::json!({
                                "from": "harness",
                                "to": {"kind": "handle", "id": target},
                                "kind": "message",
                                "body": "RECOVER_HEADLESS_WORK",
                            }),
                        },
                    )
                    .await?;
            }
            std::fs::write("root.id", headless.session.to_string())?;
            // Exit without Drop/shutdown, preserving the live durable claim.
            std::process::exit(0);
        }
        let root = headless.session;
        headless
            .run(async |headless| {
                let mut bus = engine.bus().subscribe();
                let projection = engine.read_projection(root).await?;
                let child: SessionId = projection.extensions["hya/multi-agent"]["roster"]
                    .as_object()
                    .into_iter()
                    .flat_map(|members| members.values())
                    .filter_map(|entry| entry["session"].as_str()?.parse().ok())
                    .find(|session| *session != root)
                    .ok_or_else(|| anyhow::anyhow!("recovered member missing"))?;
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let p = engine.read_projection(child).await?;
                        if p.session.messages.iter().any(|message| {
                            message.role == Role::Assistant && message.finish.is_some()
                        }) {
                            break Ok::<_, anyhow::Error>(());
                        }
                        bus.recv().await?;
                    }
                })
                .await??;
                let projection = engine.read_projection(root).await?;
                anyhow::ensure!(
                    projection.session.messages.is_empty(),
                    "recovery started an autonomous root turn"
                );
                anyhow::ensure!(headless.session == root);
                Ok(())
            })
            .await
    }
}
