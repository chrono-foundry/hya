//! `hya bundle install` and `remove`: preview, confirmation, the install
//! itself, and the activation check against the running backend.

use std::fs;
use std::path::{Path, PathBuf};

use crate::app::bundle_registry::{
    BundleInstallAction, BundleInstallPlan, BundleInstallProvenance, BundleRegistry,
    BundleRegistryError, NamespaceInstallPolicy, trust_tier_label,
};
use crate::bundle_tooling::project_install::plan_project_install;
use anyhow::Context as _;

use super::claude::stage_claude_source;
use super::{FindBackend, WriteScope, project_dir, refresh_daemon, report_refresh_errors};
use crate::bundle_tooling::PublicPackageInspection;
use crate::bundle_tooling::admin::{self as bundle_admin, InstallTarget, Removed, SelfCheck};

pub(super) struct InstallInput {
    pub(super) package: Option<PathBuf>,
    pub(super) claude: Option<PathBuf>,
    pub(super) sigstore: Option<PathBuf>,
}

/// Route `bundle install` to the package or Claude plugin source path.
pub(super) async fn install_dispatch(
    input: InstallInput,
    policy: NamespaceInstallPolicy,
    scope: WriteScope,
    yes: bool,
    db: &str,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    let InstallInput {
        package,
        claude,
        sigstore,
    } = input;
    anyhow::ensure!(
        sigstore.is_none() || (scope == WriteScope::User && package.is_some() && claude.is_none()),
        "--sigstore requires a user-scope .hyabundle install"
    );
    match (package, claude) {
        (Some(package), None) => {
            install(
                &package,
                sigstore.as_deref(),
                policy,
                scope,
                yes,
                db,
                find_backend,
            )
            .await
        }
        (None, Some(source)) => {
            let staged = stage_claude_source(&source).await?;
            let result = install(&staged, None, policy, scope, yes, db, find_backend).await;
            if let Err(error) = fs::remove_file(&staged) {
                eprintln!(
                    "hya: could not remove staged claude package {} ({error})",
                    staged.display()
                );
            }
            result
        }
        (Some(_), Some(_)) => anyhow::bail!(
            "bundle install accepts either a package or `--claude <source>`, not both"
        ),
        (None, None) => {
            anyhow::bail!("bundle install requires a bundle package or `--claude <source>`")
        }
    }
}

/// Say what a declared self-check did.
pub(super) fn report_self_check(check: SelfCheck) {
    match check {
        SelfCheck::None => println!("self-check: none declared"),
        SelfCheck::Passed(shown) => println!("self-check: passed (`{shown}`)"),
    }
}

/// After an install: ask the running backend of `db` to refresh its bundle
/// catalog now and require the installed bundle (`id` at `digest`) to be
/// published. Without a running backend it loads at the next start.
async fn prove_activation(
    db: &str,
    scope: WriteScope,
    id: &str,
    digest: &str,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    let disabled = match bundle_admin::existing_registry().await? {
        Some(registry) => registry.disabled_bundle_ids().await?.contains(id),
        None => false,
    };
    let Some(found) = find_backend(db).await else {
        if disabled {
            println!("activation: installed, disabled");
        } else {
            println!("activation: no backend runs for {db}; it loads when one starts");
        }
        return Ok(());
    };
    let directory = match scope {
        WriteScope::User => String::new(),
        WriteScope::Project => std::env::current_dir()
            .context("read the current directory")?
            .to_string_lossy()
            .into_owned(),
    };
    let response = reqwest::Client::new()
        .post(format!("{}/v2/bundles:refresh", found.url))
        .json(&serde_json::json!({ "directory": directory }))
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .with_context(|| format!("ask the backend at {} to refresh its bundles", found.url))?;
    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .await
            .context("read the bundle refresh error")?;
        anyhow::bail!("installed but not activated: the backend answered {status}: {body}");
    }
    let body = response
        .json::<hya_api::v2::RefreshBundlesResponse>()
        .await
        .context("read the bundle refresh response")?;
    report_refresh_errors(Some(id), &body.errors)
        .map_err(|error| anyhow::anyhow!("installed but not activated: {error}"))?;
    if disabled {
        println!("activation: installed, disabled");
        return Ok(());
    }
    let published = body
        .bundles
        .iter()
        .any(|bundle| bundle.id == id && bundle.prepared_digest == digest);
    if published {
        let idle = body.session_idle_secs.map_or_else(
            || "the configured idle period".to_owned(),
            |seconds| format!("{seconds}s idle"),
        );
        println!(
            "activation: published in the backend (pid {}). Stateless bundles take effect in new sessions now and in existing sessions after /reload or {idle}",
            found.pid
        );
        return Ok(());
    }
    if scope == WriteScope::Project && body.scope == "directory" {
        println!(
            "activation: {directory} is not inside a registered Project, so no session loads its \
             `.hya/bundles`; add it to a Project (TUI `/project`) to activate the bundle"
        );
        return Ok(());
    }
    anyhow::bail!(
        "installed but not activated: the backend (pid {}) does not publish {id} at the installed digest",
        found.pid
    )
}

/// What installing one package into a scope would do.
pub(super) struct InstallPreview {
    pub(super) target: String,
    pub(super) action: BundleInstallAction,
    pub(super) displaced: Vec<String>,
}

/// Plan an install of `public` into `scope` without writing anything.
///
/// `registry` is the user registry handle when one exists; `None` plans
/// against an empty registry without creating it.
pub(super) async fn preview_install(
    public: &PublicPackageInspection,
    policy: NamespaceInstallPolicy,
    scope: WriteScope,
    registry: Option<&BundleRegistry>,
) -> anyhow::Result<InstallPreview> {
    let reserved = bundle_admin::reserved_agent_ids();
    match scope {
        WriteScope::User => {
            let registry_path = crate::app::bundle_registry_path();
            let plan = if let Some(registry) = registry {
                registry
                    .plan_install(&reserved, policy, &bundle_admin::install_candidate(public))
                    .await
                    .map_err(bundle_admin::store_error)?
            } else {
                // Nothing installed yet: only the candidate's own rules apply,
                // and verify must not create the registry to learn that.
                let [incoming] = public.prepared.bundles() else {
                    anyhow::bail!("public package must contain exactly one bundle");
                };
                if let Some(agent) = incoming
                    .agents()
                    .iter()
                    .find(|agent| reserved.contains(&agent.id.as_str()))
                {
                    return Err(BundleRegistryError::BundleAgentIdReserved {
                        bundle_id: incoming.identity().id.clone(),
                        agent_id: agent.id.as_str().to_string(),
                    }
                    .into());
                }
                BundleInstallPlan {
                    action: BundleInstallAction::Install,
                    displaced: Vec::new(),
                }
            };
            Ok(InstallPreview {
                target: registry_path.display().to_string(),
                action: plan.action,
                displaced: plan.displaced,
            })
        }
        WriteScope::Project => {
            let dir = project_dir()?;
            let plan = plan_project_install(&dir, &public.files, &reserved, policy)
                .map_err(bundle_admin::project_error)?;
            Ok(InstallPreview {
                target: plan.target.display().to_string(),
                action: plan.action,
                displaced: plan
                    .displaced
                    .iter()
                    .map(|bundle| bundle.bundle_id().to_string())
                    .collect(),
            })
        }
    }
}

pub(super) fn action_label(action: &BundleInstallAction) -> String {
    match action {
        BundleInstallAction::Install => "install".to_string(),
        BundleInstallAction::Replace { installed_version } => {
            format!("replace from={installed_version}")
        }
        BundleInstallAction::Unchanged => "unchanged".to_string(),
    }
}

/// Ask `question` on stderr and read one answer line from stdin. Only `y` or
/// `yes` (any case) proceeds; anything else, including closed stdin, cancels.
pub(crate) fn confirm(summary: &str, verb: &str, yes: bool) -> anyhow::Result<()> {
    confirm_from(
        summary,
        verb,
        yes,
        std::io::stdin().lock(),
        std::io::stderr().lock(),
    )
}

fn confirm_from(
    summary: &str,
    verb: &str,
    yes: bool,
    mut reader: impl std::io::BufRead,
    mut writer: impl std::io::Write,
) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    write!(writer, "{summary}Proceed? [y/N] ").context("write confirmation prompt")?;
    writer.flush().context("flush confirmation prompt")?;
    let mut answer = String::new();
    let read = reader.read_line(&mut answer).context("read confirmation")?;
    if read == 0 {
        let _ = writeln!(writer);
        anyhow::bail!("bundle {verb} cancelled: no answer on stdin (pass -y to skip the prompt)");
    }
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        anyhow::bail!("bundle {verb} cancelled")
    }
}

async fn confirm_and_run_self_check(
    public: &crate::bundle_tooling::PublicPackageInspection,
    summary: &str,
    yes: bool,
    reader: impl std::io::BufRead,
    writer: impl std::io::Write,
) -> anyhow::Result<SelfCheck> {
    confirm_from(summary, "install", yes, reader, writer)?;
    bundle_admin::run_install_check(public).await
}

async fn install(
    package: &Path,
    sigstore: Option<&Path>,
    policy: NamespaceInstallPolicy,
    scope: WriteScope,
    yes: bool,
    db: &str,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    let public = bundle_admin::inspect_installable(package)?;
    let provenance = sigstore
        .map(|sidecar| bundle_admin::verify_install_provenance(package, sidecar, &public))
        .transpose()?;
    install_inspected(public, provenance, policy, scope, yes, db, find_backend).await
}

pub(super) async fn install_inspected(
    public: PublicPackageInspection,
    provenance: Option<BundleInstallProvenance>,
    policy: NamespaceInstallPolicy,
    scope: WriteScope,
    yes: bool,
    db: &str,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    let tier = provenance
        .as_ref()
        .map_or(crate::bundle::TrustTier::Local, |proof| proof.trust_tier());
    let trust_tier = trust_tier_label(tier);
    let [bundle] = public.prepared.bundles() else {
        anyhow::bail!("public package must contain exactly one bundle");
    };
    let identity = bundle.identity().clone();
    let digest = bundle.digest().to_string();
    // Preview against an existing registry without creating `registry.sqlite3`
    // before confirmation and self-check succeed.
    let mut registry = match scope {
        WriteScope::User => bundle_admin::existing_registry().await?,
        WriteScope::Project => None,
    };
    let preview = preview_install(&public, policy, scope, registry.as_ref()).await?;
    if preview.action == BundleInstallAction::Unchanged && provenance.is_none() {
        crate::tool_loader::check_bundle_v3_compatibility(bundle)?;
        let trust_tier = match &registry {
            Some(registry) => registry
                .snapshot_with_catalogs()
                .await?
                .bundles
                .into_iter()
                .find(|loaded| loaded.record.bundle_id == identity.id)
                .map_or("local", |loaded| trust_tier_label(loaded.trust_tier)),
            None => "local",
        };
        println!(
            "unchanged {} {} scope={} trust_tier={trust_tier}",
            identity.id,
            identity.version,
            scope.as_str()
        );
        return prove_activation(db, scope, &identity.id, &digest, find_backend).await;
    }
    let action = if preview.action == BundleInstallAction::Unchanged {
        "verify and record provenance".to_string()
    } else {
        action_label(&preview.action)
    };
    let mut summary = format!(
        "Install {} {} ({}) into {} scope\n  target: {}\n  action: {action}\n  trust_tier: {trust_tier}\n",
        identity.id,
        identity.version,
        bundle.kind().as_str(),
        scope.as_str(),
        preview.target,
    );
    let agents = bundle
        .agents()
        .iter()
        .map(|agent| agent.id.as_str())
        .collect::<Vec<_>>();
    if !agents.is_empty() {
        summary.push_str(&format!("  agents: {}\n", agents.join(",")));
    }
    if let Some(check) = bundle.check() {
        summary.push_str(&format!("  check: {}\n", check.command.join(" ")));
    }
    for displaced in &preview.displaced {
        summary.push_str(&format!("  removes: {displaced} (namespace takeover)\n"));
    }
    // Prompt BEFORE executing any package-declared check binary so declining
    // never runs untrusted package code.
    report_self_check(
        confirm_and_run_self_check(
            &public,
            &summary,
            yes,
            std::io::stdin().lock(),
            std::io::stderr().lock(),
        )
        .await?,
    );

    if scope == WriteScope::User && registry.is_none() {
        registry = Some(bundle_admin::open_registry().await?);
    }
    let project = match scope {
        WriteScope::User => None,
        WriteScope::Project => Some(project_dir()?),
    };
    let target = match (&registry, &project) {
        (Some(registry), _) => InstallTarget::User(registry),
        (None, Some(dir)) => InstallTarget::Project(dir),
        (None, None) => anyhow::bail!("user registry handle missing"),
    };
    let installed =
        bundle_admin::install_with_provenance(public, policy, target, provenance).await?;
    let action = match installed.action {
        BundleInstallAction::Install => "installed",
        BundleInstallAction::Replace { .. } => "replaced",
        BundleInstallAction::Unchanged => "unchanged",
    };
    match (installed.generation, installed.path) {
        (Some(generation), _) => println!(
            "{action} {} {} scope=user generation={generation} trust_tier={trust_tier}",
            identity.id, identity.version
        ),
        (None, Some(path)) => println!(
            "{action} {} {} scope=project path={} trust_tier={trust_tier}",
            identity.id,
            identity.version,
            path.display()
        ),
        (None, None) => println!("{action} {} {}", identity.id, identity.version),
    }
    prove_activation(db, scope, &identity.id, &digest, find_backend).await
}

pub(super) async fn remove(
    bundle_id: &str,
    scope: WriteScope,
    yes: bool,
    db: &str,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    let project = match scope {
        WriteScope::User => None,
        WriteScope::Project => Some(project_dir()?),
    };
    let summary = match &project {
        None => {
            let installed = bundle_admin::listings(None)
                .await?
                .into_iter()
                .find(|record| record.id == bundle_id && record.scope == bundle_admin::SCOPE_USER);
            let Some(record) = installed else {
                // Missing user bundle: let the removal path report the error.
                bundle_admin::remove(bundle_id, None).await?;
                anyhow::bail!("bundle `{bundle_id}` is not installed");
            };
            format!(
                "Remove {bundle_id} {} from user scope\n  registry: {}\n",
                record.version,
                crate::app::bundle_registry_path().display()
            )
        }
        Some(dir) => {
            let bundle = bundle_admin::project_bundle(dir, bundle_id)?;
            format!(
                "Remove {bundle_id} {} from project scope\n  deletes: {}\n",
                bundle.version(),
                bundle.dir().display()
            )
        }
    };
    confirm(&summary, "remove", yes)?;
    match bundle_admin::remove(bundle_id, project.as_deref()).await? {
        Removed::User { generation } => {
            println!("removed {bundle_id} scope=user generation={generation}");
        }
        Removed::Project { path } => {
            println!("removed {bundle_id} scope=project path={}", path.display());
        }
    }
    refresh_daemon(db, Some(bundle_id), find_backend).await
}

#[cfg(test)]
mod tests;
