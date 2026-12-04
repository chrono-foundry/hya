//! `hya` — the unified command-line entry point and the workspace's primary
//! shipped executable (built from the `hya-backend` package). Bare `hya` on a
//! terminal starts the Bun TUI and WebUI against the database's daemon;
//! `hya attach` connects to an existing or remote backend; subcommands select
//! headless, server, relay, auth, provider, model, session, agent, bundle,
//! doctor, update, completions, and bundle-contributed areas.

mod acp;
mod agent_cmd;
mod auth_cmd;
mod bridge;
mod bundle_cli;
mod cli_args;
mod completions_cmd;
mod config_cmd;
mod daemon;
mod db_lock;
mod db_writer;
mod doctor_cmd;
mod exec_stream;
mod frontend;
mod models_cmd;
mod permissions_cmd;
mod profile_cmd;
mod prompt;
mod provider_cmd;
mod proxy_cmd;
mod relay_doctor;
mod routed;
mod serve;
mod serve_relay;
mod sessions_cmd;
mod startup;
mod stop_signals;
mod update_cmd;

pub use hya_app::{auth, config, permission, plugins};

use std::io::{Read as _, Write as _};

use anyhow::Context as _;
use hya_app::{prepare_driver, run_headless_lead};
use hya_engine::render_transcript;
use hya_proto::SessionId;
use hya_store::SessionStore;
use tokio_util::sync::CancellationToken;

use cli_args::{
    AttachTarget, Cli, Command, DEFAULT_WEB_PORT, ExecArgs, FlagCaps, RelayCommand, ServerCommand,
    validate_flag_caps,
};
use stop_signals::{StopSignals, exit_if_stopped, run_until_stopped, start_headless_with_signals};

pub use hya_app::{
    InvocationPolicy, RuntimeConfig, agent_base_with_model, agent_with_model,
    agent_with_model_pure, discover_context_files, host_info, offline_router, open_store,
    resolve_headless_agent_name, resolve_runtime, today,
};

pub(crate) fn first_run_config_bootstrap(interactive: bool) -> anyhow::Result<()> {
    config::first_run_config_bootstrap(interactive)
}

/// Resolve `--db`: an explicit path (including `""` / `:memory:`) is kept as
/// given; omitted defaults uniformly to `$XDG_STATE_HOME/hya/sessions.db`.
fn resolve_default_db(cli_db: Option<&str>) -> String {
    if let Some(db) = cli_db {
        return db.to_string();
    }
    state_dir()
        .join("sessions.db")
        .to_string_lossy()
        .into_owned()
}

/// `db` as an absolute path (relative to the working directory), so a
/// daemon, its clients, and `hya server stop` name the same file wherever they
/// run. In-memory stores and SQLite URIs are returned unchanged.
fn absolute_db(db: String) -> String {
    if db.is_empty() || db == ":memory:" || db.starts_with("file:") || db.starts_with("sqlite:") {
        return db;
    }
    std::path::absolute(&db).map_or(db, |path| path.to_string_lossy().into_owned())
}

/// The Hya state root, created if missing. The default database and launcher
/// log live here. Use a cwd-relative directory when no root can be resolved.
fn state_dir() -> std::path::PathBuf {
    let dir =
        hya_paths::state_dir().unwrap_or_else(|| std::path::PathBuf::from(".local/state/hya"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecOutput {
    Transcript,
    Json,
    TreeJson,
}

fn read_prompt_arg(mut prompt: String) -> anyhow::Result<String> {
    if prompt == "-" {
        prompt.clear();
        std::io::stdin()
            .read_to_string(&mut prompt)
            .context("read the exec prompt from stdin as UTF-8")?;
        if prompt.ends_with('\n') {
            prompt.pop();
        }
        anyhow::ensure!(!prompt.is_empty(), "empty exec prompt on stdin");
    }
    Ok(prompt)
}

async fn resolve_continue_session(store: &SessionStore) -> anyhow::Result<SessionId> {
    let cwd = std::env::current_dir()
        .context("resolve current directory")?
        .to_string_lossy()
        .into_owned();
    let mut sessions = store.list_sessions().await.context("list sessions")?;
    sessions.sort_by_key(|a| std::cmp::Reverse(a.started_millis));
    let mut fallback: Option<SessionId> = None;
    for row in sessions {
        let proj = store.read_projection_shared(row.session).await?;
        if proj.session.parent.is_some() || proj.session.archived_at_millis().is_some() {
            continue;
        }
        if proj.session.workdir.as_deref() == Some(cwd.as_str()) {
            return Ok(row.session);
        }
        if fallback.is_none() {
            fallback = Some(row.session);
        }
    }
    fallback.ok_or_else(|| anyhow::anyhow!("no active session found to --continue"))
}

/// `hya exec` on `db`, respecting the database lock ([`db_writer`]).
#[allow(clippy::too_many_arguments)]
async fn exec_entry(
    prompt: String,
    model_override: Option<String>,
    db: &str,
    yolo: bool,
    output: ExecOutput,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
    time_budget: Option<u64>,
    trust_override: bool,
    session_arg: Option<String>,
    continue_session: bool,
) -> anyhow::Result<()> {
    hya_bundle_tooling::install_source_preparer();
    match db_writer::claim_or_memory(db, "exec").await? {
        db_writer::Writer::Server(server) => {
            if trust_override {
                db_writer::exit_unroutable(
                    "exec",
                    db,
                    &server,
                    "--trust is local to the process that runs the session",
                );
            }
            if output == ExecOutput::TreeJson {
                db_writer::exit_unroutable(
                    "exec",
                    db,
                    &server,
                    "--include-subagents requires an in-process JSON stream",
                );
            }
            if bare {
                db_writer::exit_unroutable(
                    "exec",
                    db,
                    &server,
                    "--bare cannot apply to a running server (it loaded its own bundle profile)",
                );
            }
            if bundles.is_some() {
                db_writer::exit_unroutable(
                    "exec",
                    db,
                    &server,
                    "--bundles cannot apply to a running server (it loaded its own bundle profile)",
                );
            }
            if pure {
                db_writer::exit_unroutable(
                    "exec",
                    db,
                    &server,
                    "--pure cannot apply to a running server (it loaded its own context)",
                );
            }
            if time_budget.is_some() {
                db_writer::exit_unroutable(
                    "exec",
                    db,
                    &server,
                    "--time-budget cannot apply to a running server (its clock is not this run's)",
                );
            }
            routed::exec(
                &server.url,
                routed::ExecRequest {
                    prompt,
                    model: model_override,
                    yolo,
                    json: output == ExecOutput::Json,
                    session: session_arg,
                    continue_session,
                },
            )
            .await
        }
        db_writer::Writer::Direct(store) => {
            let existing = if let Some(id) = session_arg {
                Some(id.parse::<SessionId>().context("parse --session id")?)
            } else if continue_session {
                Some(resolve_continue_session(&store).await?)
            } else {
                None
            };
            cmd_exec(
                prompt,
                model_override,
                store,
                yolo,
                output,
                bare,
                bundles,
                pure,
                time_budget,
                existing,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn cmd_exec(
    prompt: String,
    model_override: Option<String>,
    store: SessionStore,
    yolo: bool,
    output: ExecOutput,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
    time_budget: Option<u64>,
    existing_session: Option<SessionId>,
) -> anyhow::Result<()> {
    let mut signals = StopSignals::install()?;
    if let Some(seconds) = time_budget {
        hya_tool::deadline::install(std::time::Duration::from_secs(seconds));
    }
    let exit_store = store.clone();
    let mut headless = start_headless_with_signals(
        &mut signals,
        store,
        model_override,
        yolo,
        bare,
        bundles,
        pure,
        existing_session,
    )
    .await?;
    let body_result: anyhow::Result<(
        anyhow::Result<hya_proto::FinishReason>,
        Option<stop_signals::StopSignal>,
    )> = async {
        let engine = headless.built.engine();
        let session = headless.session;
        let agent = &headless.agent;
        let built = &mut headless.built;
        let mut json_printer = (output != ExecOutput::Transcript).then(|| {
            let scope = if output == ExecOutput::TreeJson {
                exec_stream::StreamScope::tree(session, engine.store().clone())
            } else {
                exec_stream::StreamScope::Single(session)
            };
            let replay_scope = scope.clone();
            let final_scope = scope.clone();
            let rx = engine.bus().subscribe();
            let engine_for_stream = engine.clone();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let task = tokio::spawn(async move {
                exec_stream::stream_until_done(
                    rx,
                    scope,
                    done_rx,
                    |pass| replay_scope.replay(engine_for_stream.store(), pass),
                    std::io::stdout(),
                )
                .await
            });
            (task, done_tx, final_scope)
        });
        let cancel = CancellationToken::new();
        let (turn, stop) = run_until_stopped(
            built,
            &mut signals,
            &cancel,
            run_headless_lead(&engine, session, agent, cancel.clone(), prompt),
        )
        .await;
        let stop_seen = stop.is_some();
        signals
            .drain_background_jobs_on_exit(&exit_store, stop_seen)
            .await;
        if !stop_seen {
            signals
                .finish_with_store_report(
                    &exit_store,
                    false,
                    built.drain(if turn.is_err() {
                        hya_proto::FinishCause::LeaderFailed
                    } else {
                        hya_proto::FinishCause::Shutdown
                    }),
                )
                .await;
        }
        if let Some((task, done_tx, final_scope)) = json_printer.take() {
            let store_for_replay = engine.store().clone();
            signals
                .finish_with_store_report(&exit_store, stop_seen, async move {
                    let _ = done_tx.send(());
                    let printer = task
                        .await
                        .map_err(|e| anyhow::anyhow!("json stream task failed: {e}"))?
                        .context("stream json envelopes")?;
                    exec_stream::finish_json_stream(
                        printer,
                        || final_scope.replay(&store_for_replay, exec_stream::ReplayPass::Lag),
                        std::io::stderr(),
                    )
                    .await
                    .context("finish json stream")
                })
                .await?;
        } else if turn.is_ok() {
            let projection = signals
                .finish_with_store_report(
                    &exit_store,
                    stop_seen,
                    engine.read_projection_shared(session),
                )
                .await
                .context("read projection")?;
            print!("{}", render_transcript(&projection));
            let _ = std::io::stdout().flush();
        }
        Ok((turn, stop))
    }
    .await;
    let already_stopped = body_result
        .as_ref()
        .ok()
        .is_some_and(|(_, stop)| stop.is_some());
    let shutdown_res = signals
        .finish_with_store_report(&exit_store, already_stopped, headless.shutdown())
        .await;
    signals
        .drain_background_jobs_on_exit(&exit_store, already_stopped)
        .await;
    let (turn, stop) = body_result?;
    shutdown_res?;
    exit_if_stopped(stop);
    turn?;
    Ok(())
}

/// Run a bundle driver headlessly in an in-memory store and print its report.
async fn cmd_driver(
    driver: &str,
    args: serde_json::Value,
    model_override: Option<String>,
    yolo: bool,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
) -> anyhow::Result<()> {
    let mut signals = StopSignals::install()?;
    let headless = start_headless_with_signals(
        &mut signals,
        open_store("").await?,
        model_override,
        yolo,
        bare,
        bundles,
        pure,
        None,
    )
    .await?;
    let (report, stop) = headless
        .run(async move |headless| {
            let cancel = CancellationToken::new();
            let request = hya_tool::host_runtime::DriverRequest {
                session: headless.session,
                agent: Some(headless.agent.name.clone()),
                model: Some(headless.agent.model.clone()),
                workdir: headless.agent.workdir.clone(),
                args,
            };
            let work = prepare_driver(&headless.built, driver, request, cancel.clone())?;
            let (report, stop) =
                run_until_stopped(&headless.built, &mut signals, &cancel, work).await;
            Ok((report, stop))
        })
        .await?;
    exit_if_stopped(stop);
    let report = report.with_context(|| format!("run driver {driver}"))?;
    finish_driver_report(&report);
    Ok(())
}

/// A `database: true` or `database: read` api route.
async fn cmd_database_api(
    cli: &Cli,
    bundle: &str,
    api: &str,
    database: &bundle_cli::Database,
    args: serde_json::Value,
    model: Option<String>,
) -> anyhow::Result<()> {
    let db_path = resolve_default_db(cli.db.as_deref());
    hya_store::validate_database_arg(&db_path)?;
    let command = database.command.as_str();
    if database.read {
        let (cwd, project_roots) = read_scope_roots(&db_path).await?;
        let body = serde_json::json!({ "args": args, "cwd": cwd.to_string_lossy() });
        if let Some(reply) = hya_app::invoke_read_only_bundle_api_for(
            bundle,
            api,
            body,
            cwd,
            project_roots,
            cli.bare,
            cli.bundles.as_deref(),
            cli.pure,
        )
        .await?
        {
            return print_api_report(bundle, api, reply.body);
        }
        let store = read_scope_store(&db_path).await?;
        return cmd_bundle_api(
            bundle,
            api,
            args,
            store,
            None,
            command,
            model,
            cli.yolo,
            cli.bare,
            cli.bundles.clone(),
            cli.pure,
            true,
        )
        .await;
    }
    let session = database
        .session(&args)
        .map(|id| {
            id.parse::<SessionId>()
                .with_context(|| format!("parse {command} Session id"))
        })
        .transpose()?;
    let claimed = if session.is_some() {
        db_writer::claim(&db_path, command).await?
    } else {
        db_writer::claim_or_memory(&db_path, command).await?
    };
    match claimed {
        db_writer::Writer::Server(server) => {
            if cli.trust.is_some() {
                db_writer::exit_unroutable(
                    command,
                    &db_path,
                    &server,
                    "--trust is local to the process that runs the session",
                );
            }
            if let Some(reason) = database.refusal(&args, cli) {
                db_writer::exit_unroutable(command, &db_path, &server, reason);
            }
            let reply = routed::bundle_api(
                &server.url,
                routed::BundleApiRequest {
                    bundle,
                    api,
                    session,
                    model,
                    args,
                },
            )
            .await?;
            print_api_report(bundle, api, reply)
        }
        db_writer::Writer::Direct(store) => {
            cmd_bundle_api(
                bundle,
                api,
                args,
                store,
                session,
                command,
                model,
                cli.yolo,
                cli.bare,
                cli.bundles.clone(),
                cli.pure,
                false,
            )
            .await
        }
    }
}

async fn read_scope_roots(
    db: &str,
) -> anyhow::Result<(std::path::PathBuf, Vec<std::path::PathBuf>)> {
    let cwd = std::env::current_dir().context("resolve current directory")?;
    let project = read_scope_project(db, &cwd).await?;
    let roots = match project {
        Some(project) if !project.roots.is_empty() => project
            .roots
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect(),
        _ => vec![cwd.clone()],
    };
    Ok((cwd, roots))
}

async fn read_scope_store(db: &str) -> anyhow::Result<SessionStore> {
    let cwd = std::env::current_dir().context("resolve current directory")?;
    let project = read_scope_project(db, &cwd).await?;
    let store = open_store("").await?;
    match project {
        Some(project) => {
            store.create_project(&project.name, &project.roots).await?;
        }
        None => {
            store
                .ensure_project_for_path(&cwd.to_string_lossy())
                .await?;
        }
    }
    Ok(store)
}

async fn read_scope_project(
    db: &str,
    cwd: &std::path::Path,
) -> anyhow::Result<Option<hya_store::Project>> {
    if db.is_empty() || !std::path::Path::new(db).try_exists()? {
        return Ok(None);
    }
    let store = SessionStore::connect_read_only(db)
        .await
        .with_context(|| format!("open existing database read-only at {db}"))?;
    Ok(hya_engine::catalog_scope::resolve_project(&store, cwd).await?)
}

/// Call a bundle's BundleApi endpoint `api` headlessly on `store` with
/// `{"args": …, "cwd": …}` and print the reply's `{stdout, stderr,
/// exit_code}`. A Session-scope endpoint gets `session` (`<command> Session …
/// was not found` when missing) or a new session, deleted again when the call
/// fails without writing to it; a Global one none.
/// `offline` composes [`startup::HeadlessRuntime::start_offline`].
#[allow(clippy::too_many_arguments)]
async fn cmd_bundle_api(
    bundle: &str,
    api: &str,
    args: serde_json::Value,
    store: SessionStore,
    session: Option<SessionId>,
    command: &str,
    model_override: Option<String>,
    yolo: bool,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
    offline: bool,
) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("resolve current directory")?;
    let body = serde_json::json!({ "args": args, "cwd": cwd.to_string_lossy() });
    let exit_store = store.clone();
    let mut signals = StopSignals::install()?;
    let started = async {
        let mut runtime = if offline {
            startup::HeadlessRuntime::start_offline(store, model_override, bare, bundles, pure)
                .await?
        } else {
            startup::HeadlessRuntime::start(store, model_override, yolo, bare, bundles, pure)
                .await?
        };
        let prepared = async {
            let endpoint = runtime
                .built
                .engine()
                .bundle_apis()
                .await
                .into_iter()
                .find(|published| published.bundle == bundle)
                .and_then(|published| {
                    published
                        .apis
                        .into_iter()
                        .find(|endpoint| endpoint.id == api)
                })
                .with_context(|| format!("bundle `{bundle}` serves no API endpoint `{api}`"))?;
            let (session, created) = match endpoint.scope {
                hya_engine::ApiScope::Session => {
                    let opened = runtime.open_session(session, command).await?;
                    let created = match session {
                        Some(_) => None,
                        None => {
                            let engine = runtime.built.engine();
                            let projection = engine.read_projection_shared(opened).await?;
                            Some((opened, projection.last_seq))
                        }
                    };
                    (Some(opened), created)
                }
                hya_engine::ApiScope::Global => (None, None),
            };
            let call = hya_engine::BundleApiCall {
                bundle: bundle.to_string(),
                method: endpoint.method,
                session,
                path: endpoint.path.as_str().to_string(),
                query: Default::default(),
                body,
            };
            Ok::<_, anyhow::Error>((call, created))
        }
        .await;
        match prepared {
            Ok((call, created)) => Ok((runtime, call, created)),
            Err(error) => {
                runtime.shutdown().await?;
                Err(error)
            }
        }
    };
    let (mut runtime, call, created) = tokio::select! {
        started = started => started?,
        stop = signals.recv() => {
            eprintln!("hya: stopping — draining store before exit");
            signals.drain_store_on_exit(&exit_store, true).await;
            hya_tool::deadline::shutdown_background_jobs().await;
            stop_signals::exit_stopped(stop);
        }
    };
    let engine = runtime.built.engine();
    let cancel = CancellationToken::new();
    let (reply, stop) = run_until_stopped(
        &runtime.built,
        &mut signals,
        &cancel,
        engine.invoke_bundle_api(call),
    )
    .await;
    let unused = match created {
        Some((session, created_at))
            if stop.is_none()
                && reply
                    .as_ref()
                    .map_or(true, |reply| reply.body["exit_code"].as_i64() != Some(0)) =>
        {
            let projection = engine.read_projection_shared(session).await;
            projection.map(|projection| (projection.last_seq == created_at).then_some(session))
        }
        _ => Ok(None),
    };
    signals
        .finish_with_store_report(&exit_store, stop.is_some(), runtime.shutdown())
        .await?;
    exit_if_stopped(stop);
    if let Some(session) = unused? {
        exit_store
            .delete_session(session)
            .await
            .context("delete the session the failed call left unused")?;
    }
    let reply = reply.map_err(|error| anyhow::anyhow!("{bundle} {api}: {error}"))?;
    print_api_report(bundle, api, reply.body)
}

fn finish_driver_report(report: &hya_tool::host_runtime::DriverReport) {
    print!("{}", report.stdout);
    eprint!("{}", report.stderr);
    let _ = std::io::stdout().flush();
    if report.exit_code != 0 {
        std::process::exit(report.exit_code);
    }
}

fn print_api_report(bundle: &str, api: &str, body: serde_json::Value) -> anyhow::Result<()> {
    let report: hya_tool::host_runtime::DriverReport = serde_json::from_value(body)
        .with_context(|| format!("{bundle} {api} replied without stdout/stderr/exit_code"))?;
    finish_driver_report(&report);
    Ok(())
}

fn print_abi_info(json: bool) -> anyhow::Result<()> {
    let info = serde_json::json!({
        "hya_version": hya_version::VERSION,
        "target": hya_version::TARGET,
        "abi_major": hya_tool_loader::ABI_VERSION_V3,
        "interfaces": hya_tool_loader::ABI_V3_REVISIONS
            .iter().map(|(name, id, _)| (name, id)).collect::<std::collections::BTreeMap<_, _>>(),
        "revisions": hya_tool_loader::ABI_V3_REVISIONS
            .iter().map(|(name, _, revision)| (name, revision)).collect::<std::collections::BTreeMap<_, _>>(),
        "abi_semver": hya_version::ABI_VERSION,
    });
    let ledger: hya_native_v3_wire::lifecycle::Ledger =
        serde_json::from_str(hya_native_v3_wire::lifecycle::LEDGER)
            .context("parse embedded Native ABI v3 lifecycle ledger")?;
    let host_minor = semver::Version::parse(hya_version::VERSION)?.minor;
    let row = |name: &str,
               id,
               revision,
               lifecycle: hya_native_v3_wire::lifecycle::Lifecycle<'_>,
               inherited_retirement| {
        serde_json::json!({
            "name": name,
            "id": id,
            "revision": revision,
            "introduced_in": lifecycle.introduced_in,
            "deprecated_in": lifecycle.deprecated_in,
            "remove_after": lifecycle.remove_after,
            "status": if inherited_retirement { "retired" } else { lifecycle.status(host_minor) },
        })
    };

    if json {
        let table: Vec<_> = ledger
            .interfaces
            .iter()
            .map(|interface| {
                let mut entry = row(
                    &interface.name,
                    interface.id,
                    interface.revision,
                    interface.lifecycle(),
                    false,
                );
                entry["methods"] = serde_json::Value::Array(
                    interface
                        .methods
                        .iter()
                        .map(|method| {
                            row(
                                &method.name,
                                method.id,
                                method.revision,
                                method.lifecycle(),
                                interface.retired,
                            )
                        })
                        .collect(),
                );
                entry
            })
            .collect();
        let mut info = info;
        info["interface_table"] = serde_json::Value::Array(table);
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        if let Some(fields) = info.as_object() {
            for (key, value) in fields {
                println!("{key}={}", value.as_str().unwrap_or(&value.to_string()));
            }
        }
        println!(
            "\nID   REV  INTRODUCED  DEPRECATED  REMOVE AFTER  STATUS      INTERFACE / METHOD"
        );
        let print_row = |name: &str,
                         id,
                         revision,
                         lifecycle: hya_native_v3_wire::lifecycle::Lifecycle<'_>,
                         inherited_retirement| {
            let status = if inherited_retirement {
                "retired"
            } else {
                lifecycle.status(host_minor)
            };
            println!(
                "{id:<4} {revision:<4} {:<11} {:<11} {:<13} {status:<11} {name}",
                lifecycle.introduced_in,
                lifecycle.deprecated_in.unwrap_or("-"),
                lifecycle.remove_after.unwrap_or("-"),
            );
        };
        for interface in &ledger.interfaces {
            print_row(
                &interface.name,
                interface.id,
                interface.revision,
                interface.lifecycle(),
                false,
            );
            for method in &interface.methods {
                print_row(
                    &format!("  {}", method.name),
                    method.id,
                    method.revision,
                    method.lifecycle(),
                    interface.retired,
                );
            }
        }
    }
    Ok(())
}
/// Runs the `hya` command line; the binary's `main` only calls this.
pub fn cli_main() -> anyhow::Result<()> {
    // glibc raises its mmap threshold to the size of each large block freed (up
    // to 32 MiB), so the multi-megabyte buffers of bundle verification then
    // come from arenas and stay resident as fragmentation for the process
    // lifetime. A fixed threshold keeps bundle-sized blocks out of the arenas.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: no other thread exists yet; the parameter takes a byte count.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 4 << 20);
    }
    let argv: Vec<_> = std::env::args_os().collect();
    match bundle_cli::parse_core(&argv)? {
        Ok(cli) => run(cli, None),
        Err(scan) => {
            let runtime = build_current_thread_runtime()?;
            match runtime.block_on(bundle_cli::parse_bundled(argv, scan))? {
                bundle_cli::Parsed::Core(cli) => {
                    let reused = uses_current_thread_runtime(&cli).then_some(runtime);
                    run(cli, reused)
                }
                bundle_cli::Parsed::Bundle {
                    cli,
                    route,
                    args,
                    label,
                } => {
                    drop(runtime);
                    build_runtime()?.block_on(run_bundle_command(cli, route, args, &label))
                }
            }
        }
    }
}

fn build_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build the Tokio runtime")
}

fn build_current_thread_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build the single-threaded Tokio runtime")
}

fn uses_current_thread_runtime(cli: &Cli) -> bool {
    if cli.print.is_some() {
        return false;
    }
    matches!(
        &cli.command,
        None | Some(
            Command::Attach(_)
                | Command::Permissions { .. }
                | Command::Config { .. }
                | Command::Auth { .. }
                | Command::Provider { .. }
                | Command::Bundle {
                    command: hya_bundle_tooling::cli::BundleCommand::List { .. }
                }
                | Command::Server {
                    action: cli_args::ServerCommand::Start { .. }
                        | cli_args::ServerCommand::Stop { .. }
                        | cli_args::ServerCommand::Restart { .. }
                        | cli_args::ServerCommand::Status { .. }
                        | cli_args::ServerCommand::Logs { .. }
                }
        )
    )
}

/// A bundle-contributed command (top-level or nested under a namespace).
async fn run_bundle_command(
    cli: Cli,
    route: bundle_cli::Route,
    args: serde_json::Value,
    label: &str,
) -> anyhow::Result<()> {
    hya_bundle_tooling::install_source_preparer();
    if cli.print.is_some() {
        anyhow::bail!("-p/--print cannot be combined with `{label}`");
    }
    cli_args::reject_bare_only_flags(&cli)?;
    validate_flag_caps(&cli, label, route.flag_caps())?;
    if matches!(&route, bundle_cli::Route::Api { bundle, .. } if bundle == "hya/workflow") {
        startup::preflight_project_trust(&cli)?;
    } else {
        startup::apply_trust_override(&cli);
    }
    let model = cli_args::merge_model_effort(cli.model.clone(), cli.effort.clone())?;
    if let bundle_cli::Route::Api {
        bundle,
        api,
        database: Some(database),
    } = &route
    {
        return cmd_database_api(&cli, bundle, api, database, args, model).await;
    }
    let err_label = route.label().to_string();
    run_route(
        route,
        args,
        model,
        cli.yolo,
        cli.bare,
        cli.bundles,
        cli.pure,
    )
    .await
    .inspect_err(|error| eprintln!("{err_label} error: {error:#}"))
}

async fn run_route(
    route: bundle_cli::Route,
    args: serde_json::Value,
    model: Option<String>,
    yolo: bool,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
) -> anyhow::Result<()> {
    match route {
        bundle_cli::Route::Driver(driver) => {
            cmd_driver(&driver, args, model, yolo, bare, bundles, pure).await
        }
        bundle_cli::Route::Api { bundle, api, .. } => {
            let cwd = std::env::current_dir().context("resolve current directory")?;
            let body = serde_json::json!({ "args": &args, "cwd": cwd.to_string_lossy() });
            if let Some(reply) = hya_app::invoke_stateless_bundle_api_for(
                &bundle,
                &api,
                body,
                cwd,
                bare,
                bundles.as_deref(),
                pure,
            )
            .await?
            {
                return print_api_report(&bundle, &api, reply.body);
            }
            cmd_bundle_api(
                &bundle,
                &api,
                args,
                open_store("").await?,
                None,
                &api,
                model,
                yolo,
                bare,
                bundles,
                pure,
                false,
            )
            .await
        }
    }
}

fn run(mut cli: Cli, runtime: Option<tokio::runtime::Runtime>) -> anyhow::Result<()> {
    if let Some(ref db) = cli.db {
        hya_store::validate_database_arg(db)?;
    }
    if cli.command.is_some() {
        if cli.print.is_some() {
            anyhow::bail!("-p/--print cannot be combined with a subcommand");
        }
        cli_args::reject_bare_only_flags(&cli)?;
    }
    match cli.command.take() {
        Some(Command::Bundle {
            command:
                hya_bundle_tooling::cli::BundleCommand::Verify {
                    package,
                    conformance: true,
                    conformance_worker,
                    ..
                },
        }) => {
            validate_flag_caps(&cli, "hya bundle verify", FlagCaps::NONE)?;
            hya_bundle_tooling::cli::verify_conformance(&package, conformance_worker)
        }
        Some(Command::Trust { command }) => {
            validate_flag_caps(&cli, "hya trust", FlagCaps::NONE)?;
            permissions_cmd::trust(command)
        }
        Some(Command::Profile { command }) => {
            validate_flag_caps(&cli, "hya profile", FlagCaps::NONE)?;
            profile_cmd::run(command)
        }
        Some(Command::Abi {
            command: cli_args::AbiCommand::Info { json },
        }) => {
            validate_flag_caps(&cli, "hya abi info", FlagCaps::NONE)?;
            print_abi_info(json)
        }
        Some(Command::Config {
            command: config_cmd::ConfigCommand::Schema { kind, output },
        }) => {
            validate_flag_caps(&cli, "hya config", FlagCaps::NONE)?;
            config_cmd::schema(&kind, output)
        }
        command => {
            cli.command = command;
            let runtime = match runtime {
                Some(runtime) => runtime,
                None if uses_current_thread_runtime(&cli) => build_current_thread_runtime()?,
                None => build_runtime()?,
            };
            runtime.block_on(run_async(cli))
        }
    }
}

async fn run_async(mut cli: Cli) -> anyhow::Result<()> {
    // `-p / --print <PROMPT>`: permanent single-turn headless shortcut to `exec`.
    if let Some(raw_prompt) = cli.print.clone() {
        cli_args::reject_bare_only_flags(&cli)?;
        validate_flag_caps(&cli, "hya -p", FlagCaps::HEADLESS_RUNTIME)?;
        startup::preflight_project_trust(&cli)?;
        let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
        let prompt = read_prompt_arg(raw_prompt)?;
        let db = absolute_db(resolve_default_db(cli.db.as_deref()));
        let trust_override = cli.trust.is_some();
        return exec_entry(
            prompt,
            model,
            &db,
            cli.yolo,
            ExecOutput::Transcript,
            cli.bare,
            cli.bundles,
            cli.pure,
            None,
            trust_override,
            None,
            false,
        )
        .await;
    }

    match cli.command.take() {
        Some(Command::Trust { .. } | Command::Profile { .. } | Command::Abi { .. }) => {
            unreachable!("synchronous command dispatched before Tokio")
        }
        Some(Command::Permissions { command }) => {
            validate_flag_caps(&cli, "hya permissions", FlagCaps::DB_ONLY)?;
            let db = absolute_db(resolve_default_db(cli.db.as_deref()));
            permissions_cmd::permissions(command, &db).await
        }
        Some(Command::Config { command }) => {
            let caps = match &command {
                config_cmd::ConfigCommand::Schema { .. } => {
                    unreachable!("config schema dispatched before Tokio")
                }
                config_cmd::ConfigCommand::Validate { .. }
                | config_cmd::ConfigCommand::Paths { .. } => FlagCaps::DB_ONLY,
                config_cmd::ConfigCommand::Show { .. } => FlagCaps {
                    model: true,
                    yolo: true,
                    bundles: true,
                    pure: false,
                    db: true,
                    trust: false,
                },
            };
            validate_flag_caps(&cli, "hya config", caps)?;
            let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
            let db = absolute_db(resolve_default_db(cli.db.as_deref()));
            config_cmd::run(
                command,
                &db,
                model,
                cli.bare,
                cli.bundles.as_deref(),
                cli.yolo,
            )
            .await
        }
        // Bare `hya`: local TUI + WebUI against the local database's daemon.
        None => {
            validate_flag_caps(&cli, "hya", FlagCaps::FULL_RUNTIME)?;
            let web_port = cli.web_port.unwrap_or(DEFAULT_WEB_PORT);
            let allow_hosts = cli_args::bare_allow_hosts(&cli)?;
            let resume = cli_args::resolve_resume(cli.continue_session, cli.resume.as_deref());
            let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
            use std::io::IsTerminal as _;
            if frontend::should_launch(
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
            ) {
                return frontend::run(frontend::LaunchRequest {
                    port: web_port,
                    db: absolute_db(resolve_default_db(cli.db.as_deref())),
                    backend: None,
                    resume,
                    model,
                    yolo: cli.yolo,
                    bare: cli.bare,
                    bundles: cli.bundles,
                    pure: cli.pure,
                    state_dir: state_dir(),
                    connect: None,
                    connect_relay_ca: None,
                    allow_hosts,
                })
                .await;
            }
            println!(
                "hya {} — a multi-agent coding agent",
                env!("CARGO_PKG_VERSION")
            );
            println!(
                "Run `hya` in a terminal to start the TUI and WebUI \
                 (http://127.0.0.1:{web_port}; needs Bun). Without a terminal, try \
                 `hya exec \"<prompt>\"`, `hya -p \"<prompt>\"`, `hya server start`, or `hya --help`."
            );
            Ok(())
        }
        Some(Command::Attach(ref args)) => {
            validate_flag_caps(&cli, "hya attach", FlagCaps::ATTACH)?;
            let target = cli_args::resolve_attach_target(args)?;
            let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
            let web_port = args.web_port.unwrap_or(DEFAULT_WEB_PORT);
            let resume = cli_args::resolve_resume(args.continue_session, args.resume.as_deref());
            use std::io::IsTerminal as _;
            anyhow::ensure!(
                frontend::should_launch(
                    std::io::stdin().is_terminal(),
                    std::io::stdout().is_terminal(),
                ),
                "hya attach requires an interactive terminal (use `hya relay bridge` for a headless loopback bridge)"
            );
            let (backend, connect, connect_relay_ca) = match target {
                AttachTarget::Http(url) => (Some(url), None, None),
                AttachTarget::Relay {
                    source,
                    ca,
                    transport,
                } => {
                    if bridge::exposed_in_argv(&source) {
                        eprintln!("hya: {}", bridge::ARGV_WARNING);
                    }
                    let link = bridge::read_link(&source, "hya attach")?;
                    (None, Some(bridge::with_transport(link, transport)), ca)
                }
            };
            frontend::run(frontend::LaunchRequest {
                port: web_port,
                db: String::new(),
                backend,
                resume,
                model,
                yolo: false,
                bare: false,
                bundles: None,
                pure: false,
                state_dir: state_dir(),
                connect,
                connect_relay_ca,
                allow_hosts: Vec::new(),
            })
            .await
        }
        Some(Command::Exec(ExecArgs {
            prompt,
            json,
            include_subagents,
            time_budget,
            continue_session,
            session,
            ephemeral,
        })) => {
            validate_flag_caps(&cli, "hya exec", FlagCaps::HEADLESS_RUNTIME)?;
            startup::preflight_project_trust(&cli)?;
            if ephemeral && cli.db.is_some() {
                anyhow::bail!("--ephemeral conflicts with --db");
            }
            let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
            let prompt = read_prompt_arg(prompt)?;
            let output = if include_subagents {
                ExecOutput::TreeJson
            } else if json {
                ExecOutput::Json
            } else {
                ExecOutput::Transcript
            };
            let db = if ephemeral {
                String::new()
            } else {
                absolute_db(resolve_default_db(cli.db.as_deref()))
            };
            exec_entry(
                prompt,
                model,
                &db,
                cli.yolo,
                output,
                cli.bare,
                cli.bundles,
                cli.pure,
                time_budget,
                cli.trust.is_some(),
                session,
                continue_session,
            )
            .await
        }
        Some(Command::Acp(args)) => {
            hya_bundle_tooling::install_source_preparer();
            validate_flag_caps(&cli, "hya acp", FlagCaps::ACP)?;
            startup::preflight_project_trust(&cli)?;
            let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
            acp::run(
                absolute_db(resolve_default_db(cli.db.as_deref())),
                model,
                cli.bare,
                cli.bundles,
                cli.pure,
                args.temp,
            )
            .await
        }
        Some(Command::Server { action }) => match action {
            ServerCommand::Run {
                bind,
                allow_host,
                ephemeral,
                relay,
            } => {
                validate_flag_caps(&cli, "hya server run", FlagCaps::FULL_RUNTIME)?;
                if ephemeral && cli.db.is_some() {
                    anyhow::bail!("--ephemeral conflicts with --db");
                }
                let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
                let db = if ephemeral {
                    String::new()
                } else {
                    absolute_db(resolve_default_db(cli.db.as_deref()))
                };
                serve::cmd_serve(
                    bind,
                    db,
                    model,
                    cli.yolo,
                    cli.bare,
                    cli.bundles,
                    cli.pure,
                    relay,
                    allow_host,
                )
                .await
            }
            action @ (ServerCommand::Start { .. } | ServerCommand::Restart { .. }) => {
                let label = if matches!(action, ServerCommand::Start { .. }) {
                    "hya server start"
                } else {
                    "hya server restart"
                };
                validate_flag_caps(&cli, label, FlagCaps::FULL_RUNTIME)?;
                let model = cli_args::merge_model_effort(cli.model, cli.effort)?;
                serve::cmd_server_action(
                    action,
                    absolute_db(resolve_default_db(cli.db.as_deref())),
                    model,
                    cli.yolo,
                    cli.bare,
                    cli.bundles,
                    cli.pure,
                )
                .await
            }
            action @ (ServerCommand::Stop { .. }
            | ServerCommand::Status { .. }
            | ServerCommand::Logs { .. }) => {
                let label = match &action {
                    ServerCommand::Stop { .. } => "hya server stop",
                    ServerCommand::Status { .. } => "hya server status",
                    ServerCommand::Logs { .. } => "hya server logs",
                    _ => "hya server",
                };
                validate_flag_caps(&cli, label, FlagCaps::DB_ONLY)?;
                serve::cmd_server_action(
                    action,
                    absolute_db(resolve_default_db(cli.db.as_deref())),
                    None,
                    false,
                    false,
                    None,
                    false,
                )
                .await
            }
        },
        Some(Command::Relay { command }) => match command {
            RelayCommand::Proxy(args) => {
                validate_flag_caps(&cli, "hya relay proxy", FlagCaps::NONE)?;
                proxy_cmd::cmd_proxy(args).await
            }
            RelayCommand::Bridge(args) => {
                validate_flag_caps(&cli, "hya relay bridge", FlagCaps::NONE)?;
                bridge::cmd_bridge(args).await
            }
            RelayCommand::Doctor(args) => {
                validate_flag_caps(&cli, "hya relay doctor", FlagCaps::NONE)?;
                let code = relay_doctor::run(args).await?;
                std::process::exit(code);
            }
            other => {
                validate_flag_caps(&cli, "hya relay", FlagCaps::DB_ONLY)?;
                let db = absolute_db(resolve_default_db(cli.db.as_deref()));
                serve_relay::run(other, &db).await
            }
        },
        Some(Command::Auth { command }) => {
            let (label, caps) = match &command {
                auth_cmd::AuthCommand::Login { .. } => ("hya auth login", FlagCaps::BUNDLES_AND_DB),
                auth_cmd::AuthCommand::Logout { .. } => {
                    ("hya auth logout", FlagCaps::BUNDLES_AND_DB)
                }
                auth_cmd::AuthCommand::Use { .. } => ("hya auth use", FlagCaps::DB_ONLY),
                auth_cmd::AuthCommand::List { .. } => ("hya auth list", FlagCaps::NONE),
            };
            validate_flag_caps(&cli, label, caps)?;
            let db = absolute_db(resolve_default_db(cli.db.as_deref()));
            auth_cmd::run(command, &db, cli.bare, cli.bundles.as_deref(), cli.pure).await
        }
        Some(Command::Provider { command }) => {
            let (label, caps) = match &command {
                provider_cmd::ProviderCommand::Add(_) => {
                    ("hya provider add", FlagCaps::BUNDLES_AND_DB)
                }
                provider_cmd::ProviderCommand::List { .. } => {
                    ("hya provider list", FlagCaps::BUNDLES_AND_DB)
                }
                provider_cmd::ProviderCommand::Remove { .. } => {
                    ("hya provider remove", FlagCaps::DB_ONLY)
                }
            };
            validate_flag_caps(&cli, label, caps)?;
            provider_cmd::run(
                command,
                absolute_db(resolve_default_db(cli.db.as_deref())),
                cli.bare,
                cli.bundles.as_deref(),
                cli.pure,
            )
            .await
        }
        Some(Command::Model { command }) => match command {
            models_cmd::ModelCommand::Default { model, json } => {
                validate_flag_caps(&cli, "hya model default", FlagCaps::NONE)?;
                models_cmd::cmd_default(model, json)
            }
            models_cmd::ModelCommand::List {
                provider,
                refresh,
                json,
            } => {
                validate_flag_caps(&cli, "hya model list", FlagCaps::BUNDLES_AND_DB)?;
                first_run_config_bootstrap(false)?;
                let db = absolute_db(resolve_default_db(cli.db.as_deref()));
                let refreshed = if refresh && !cli.bare && cli.bundles.is_none() && !cli.pure {
                    provider_cmd::refresh_through_backend(&db, provider.as_deref()).await?
                } else {
                    None
                };
                let mut runtime = resolve_runtime(
                    None,
                    hya_app::RuntimeFlags {
                        bare: cli.bare,
                        bundles: cli.bundles,
                        pure: cli.pure,
                    },
                )
                .await?;
                if let Some(refreshed) = &refreshed {
                    runtime
                        .pending_discovery
                        .retain(|entry| !refreshed.contains(&entry.provider_id));
                }
                if refresh && refreshed.is_none() {
                    let ids = provider
                        .clone()
                        .map(|id| std::collections::BTreeSet::from([id]));
                    let rebuilt = config::rebuild_providers(
                        ids.as_ref(),
                        config::DiscoverMode::Always,
                        runtime.catalog.as_ref(),
                        &runtime.router,
                        &runtime.kinds,
                    )
                    .await
                    .context("refresh provider catalog")?;
                    for (provider_id, discovery) in &rebuilt.discovery {
                        if let Some(error) = discovery.error_message() {
                            eprintln!(
                                "hya: {provider_id}: model list {}: {error}",
                                discovery.label()
                            );
                        }
                    }
                    runtime.router = rebuilt.router;
                    runtime.catalog = rebuilt.catalog;
                } else if !runtime.pending_discovery.is_empty() {
                    let pending = std::mem::take(&mut runtime.pending_discovery);
                    let (router, catalog) = config::refresh_pending_catalogs(
                        pending,
                        runtime.catalog.as_ref(),
                        &runtime.router,
                    )
                    .await
                    .context("refresh provider catalog")?;
                    runtime.router = router;
                    runtime.catalog = catalog;
                }
                models_cmd::cmd_models(&runtime.catalog, provider, json)
            }
        },
        Some(Command::Session { command }) => {
            validate_flag_caps(&cli, "hya session", FlagCaps::DB_ONLY)?;
            sessions_cmd::run(resolve_default_db(cli.db.as_deref()), command).await
        }
        Some(Command::Agent { command }) => {
            validate_flag_caps(&cli, "hya agent list", FlagCaps::BUNDLES_ONLY)?;
            agent_cmd::run(command, cli.bare, cli.bundles.as_deref(), cli.pure).await
        }
        Some(Command::Bundle { command }) => {
            use hya_bundle_tooling::cli::BundleCommand;
            let (label, caps) = match &command {
                BundleCommand::List { .. } => ("hya bundle list", FlagCaps::BUNDLES_ONLY),
                BundleCommand::Search { .. } => ("hya bundle search", FlagCaps::BUNDLES_ONLY),
                BundleCommand::Install { .. } => ("hya bundle install", FlagCaps::DB_ONLY),
                BundleCommand::Upgrade { .. } => ("hya bundle upgrade", FlagCaps::DB_ONLY),
                BundleCommand::Remove { .. } => ("hya bundle remove", FlagCaps::DB_ONLY),
                BundleCommand::Enable { .. } => ("hya bundle enable", FlagCaps::DB_ONLY),
                BundleCommand::Disable { .. } => ("hya bundle disable", FlagCaps::DB_ONLY),
                BundleCommand::Refresh => ("hya bundle refresh", FlagCaps::DB_ONLY),
                BundleCommand::Registry(_) => ("hya bundle registry", FlagCaps::NONE),
                BundleCommand::Mirror { .. } => ("hya bundle mirror", FlagCaps::NONE),
                BundleCommand::Info { .. } => ("hya bundle info", FlagCaps::NONE),
                BundleCommand::Schema { .. } => ("hya bundle schema", FlagCaps::NONE),
                BundleCommand::Pack { .. } => ("hya bundle pack", FlagCaps::NONE),
                BundleCommand::Verify { .. } => ("hya bundle verify", FlagCaps::NONE),
            };
            validate_flag_caps(&cli, label, caps)?;
            let selection = hya_app::builtin_selection_for(cli.bare, cli.bundles.as_deref())?;
            hya_bundle_tooling::cli::run_with_selection(
                command,
                absolute_db(resolve_default_db(cli.db.as_deref())),
                &daemon::find_backend,
                &selection,
                cli.pure,
            )
            .await
        }
        Some(Command::Doctor { json }) => {
            validate_flag_caps(&cli, "hya doctor", FlagCaps::BUNDLES_AND_DB)?;
            let db = absolute_db(resolve_default_db(cli.db.as_deref()));
            let code =
                doctor_cmd::run(&db, cli.bare, cli.bundles.as_deref(), cli.pure, json).await?;
            std::process::exit(code);
        }
        Some(Command::UpdatePreflight { socket, args }) => {
            update_cmd::preflight(&socket, &args).await
        }
        Some(Command::Update(install)) => {
            validate_flag_caps(&cli, "hya update", FlagCaps::DB_ONLY)?;
            update_cmd::run(&install, &resolve_default_db(cli.db.as_deref())).await
        }
        Some(Command::Completions { shell }) => {
            validate_flag_caps(&cli, "hya completions", FlagCaps::BUNDLES_ONLY)?;
            let cmd =
                bundle_cli::build_full_command(cli.bare, cli.bundles.as_deref(), cli.pure).await?;
            print!("{}", completions_cmd::render(shell, &cmd));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stop_signals::StopSignal;
    use hya_proto::{FinishCause, ModelRef};
    use std::sync::Arc;

    struct InterruptProvider(tokio::sync::mpsc::UnboundedSender<SessionId>);

    #[async_trait::async_trait]
    impl hya_provider::Provider for InterruptProvider {
        fn id(&self) -> &str {
            "hya"
        }
        fn capabilities(&self, model: &ModelRef) -> Option<hya_provider::Capabilities> {
            hya_provider::Provider::capabilities(&hya_provider::DevProvider::new(), model)
        }
        async fn stream(
            &self,
            _request: hya_provider::CompletionRequest,
            session: SessionId,
            _message: hya_proto::MessageId,
        ) -> Result<hya_provider::EventStream, hya_provider::ProviderError> {
            let _ = self.0.send(session);
            std::future::pending().await
        }
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn headless_interrupt_drain_preserves_user_cancel_without_restore() {
        hya_bundle_tooling::install_source_preparer();
        let (entered, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let router = hya_provider::ProviderRouter::new().with(Arc::new(InterruptProvider(entered)));
        let agent = agent_with_model_pure("hya/offline", None);
        let settings = config::EngineSettings::default();
        let mut built = hya_app::build_session_engine_pure(
            SessionStore::connect_memory().await.unwrap(),
            router,
            &agent,
            Default::default(),
            Vec::new(),
            (InvocationPolicy::default(), settings),
        )
        .await
        .unwrap();
        let engine = built.engine();
        let root = engine
            .create(hya_engine::CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_proto::SessionKind::Project,
            })
            .await
            .unwrap();
        engine
            .headless_run_lines(root, hya_tool::host_runtime::HeadlessRunPhase::Start)
            .await;
        engine.notify_runtime_restored().await.unwrap();
        let child = engine
            .create(hya_engine::CreateSession {
                parent: Some(root),
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_proto::SessionKind::Project,
            })
            .await
            .unwrap();
        let mut turns = Vec::new();
        for session in [root, child] {
            let admitted = engine
                .admit_turn(
                    session,
                    hya_tool::host_runtime::TurnStart::Always,
                    &CancellationToken::new(),
                    async {
                        engine
                            .admit_user_prompt(session, "work".into())
                            .await
                            .map(Some)
                    },
                )
                .await
                .unwrap()
                .unwrap();
            let engine = engine.clone();
            let agent = agent.clone();
            turns.push(tokio::spawn(async move {
                engine
                    .run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None)
                    .await
            }));
        }
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
                .unwrap();
        }
        built.drain(StopSignal::Interrupt.cause()).await;
        for turn in turns {
            turn.await.unwrap().unwrap();
        }
        assert!(
            engine
                .store()
                .list_pending_resumes()
                .await
                .unwrap()
                .is_empty()
        );
        for session in [root, child] {
            let projection = engine.read_projection(session).await.unwrap();
            let answer = projection
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role == hya_proto::Role::Assistant)
                .unwrap();
            assert_eq!(answer.cause, Some(FinishCause::UserCancel));
        }
        built.shutdown().await.unwrap();
    }
}
