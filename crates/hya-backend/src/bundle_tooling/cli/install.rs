//! `hya bundle` install, remove, inventory, schema, and remote registry commands.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::app::bundle_registry::{
    BundleInstallAction, BundleInstallPlan, BundleInstallProvenance, BundleRegistry,
    BundleRegistryError, BundleRegistryRecord, NamespaceInstallPolicy, trust_tier_label,
};
use crate::bundle::{PreparedCatalog, TrustTier};
use crate::bundle_tooling::PublicPackageInspection;
use crate::bundle_tooling::admin::{self as bundle_admin, InstallTarget, Removed, SelfCheck};
use crate::bundle_tooling::project_install::{
    ProjectBundle, find_project_bundle, plan_project_install, try_project_bundles,
};
use crate::bundle_tooling::registry::{
    ArtifactTarget, BundleSpec, RegistryConfig, RegistryEntry, RegistryError, SelectedBundle,
    find_bundle, find_profile, resolve_selected, select,
    source_build::{self, BuildOptions},
};
use crate::server::BundleListing;
use anyhow::{Context as _, bail};
use semver::Version;
use serde_json::{Value, json};

use super::{
    FindBackend, ReadScope, RegistryCommand, WriteScope, check, installed_record_if_exists,
    post_refresh, project_bundles_dir, project_dir, refresh_daemon, report_refresh_errors,
    stage_claude_source,
};

const BUILTIN_SCOPE: &str = "builtin";
pub(super) struct InstallPreview {
    pub(super) target: String,
    pub(super) action: BundleInstallAction,
    pub(super) displaced: Vec<String>,
}
struct Row {
    name: String,
    version: String,
    agents: String,
    state: String,
    kind: String,
    scope: &'static str,
    hay: String,
}
struct InfoMeta<'a> {
    origin: &'a str,
    scope: Option<&'a str>,
    tier: &'a str,
    format: &'a str,
    path: Option<String>,
    state: &'a str,
    src_dig: Option<String>,
    prep_dig: &'a str,
}
enum Scoped {
    Project(Box<ProjectBundle>),
    User(
        Box<crate::app::bundle_registry::LoadedBundleRegistryRecord>,
        bool,
    ),
}
pub(super) struct RegOpts<'a> {
    pub(super) policy: NamespaceInstallPolicy,
    pub(super) scope: WriteScope,
    pub(super) require_official: bool,
    pub(super) yes: bool,
    pub(super) db: &'a str,
    pub(super) fb: &'a FindBackend,
}

fn print_json(v: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}
pub(super) fn report_self_check(chk: SelfCheck) {
    match chk {
        SelfCheck::None => println!("self-check: none declared"),
        SelfCheck::Passed(s) => println!("self-check: passed (`{s}`)"),
    }
}
pub(super) fn action_label(a: &BundleInstallAction) -> String {
    match a {
        BundleInstallAction::Install => "install".into(),
        BundleInstallAction::Replace { installed_version } => {
            format!("replace from={installed_version}")
        }
        BundleInstallAction::Unchanged => "unchanged".into(),
    }
}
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
    mut r: impl std::io::BufRead,
    mut w: impl std::io::Write,
) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    write!(w, "{summary}Proceed? [y/N] ")?;
    w.flush()?;
    let mut ans = String::new();
    if r.read_line(&mut ans)? == 0 {
        let _ = writeln!(w);
        bail!("bundle {verb} cancelled: no answer on stdin (pass -y to skip)");
    }
    check(
        matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        format!("bundle {verb} cancelled"),
    )
}
fn to_row(l: BundleListing) -> Row {
    let mut hay = l.id.to_lowercase();
    for id in l
        .components
        .agents
        .iter()
        .chain(&l.components.skills)
        .chain(&l.components.tools)
    {
        hay.push('\n');
        hay.push_str(&id.to_lowercase());
    }
    let un = l.state == "unreadable";
    let state = if un {
        if l.enabled {
            "unreadable (reinstall)"
        } else {
            "disabled, unreadable (reinstall)"
        }
        .into()
    } else {
        l.state
    };
    let scope = match l.scope.as_str() {
        bundle_admin::SCOPE_USER => "user",
        bundle_admin::SCOPE_PROJECT => "project",
        _ => BUILTIN_SCOPE,
    };
    Row {
        agents: if un {
            "-".into()
        } else {
            l.components.agents.join(",")
        },
        kind: if un { "-".into() } else { l.kind },
        state,
        scope,
        name: l.id,
        version: l.version,
        hay,
    }
}
fn row_json(r: &Row) -> Value {
    json!({ "name": r.name, "version": r.version, "agents": r.agents, "state": r.state, "kind": r.kind, "scope": r.scope })
}
fn print_rows<'a>(rows: impl Iterator<Item = &'a Row>) {
    println!("NAME VERSION AGENT STATE KIND SCOPE");
    for r in rows {
        println!(
            "{} {} {} {} {} {}",
            r.name, r.version, r.agents, r.state, r.kind, r.scope
        );
    }
}
fn print_info(cat: &PreparedCatalog, m: InfoMeta<'_>, is_json: bool) -> anyhow::Result<()> {
    fn rids(rs: &[crate::bundle::PreparedResource]) -> Vec<&str> {
        rs.iter().map(|r| r.stable_id.as_str()).collect()
    }
    let b = &cat.bundles()[0];
    let id = &b.identity().id;
    let doc = json!({
        "name": id, "version": b.identity().version, "publisher": b.identity().publisher, "origin": m.origin, "scope": m.scope, "format": m.format, "path": m.path,
        "state": m.state, "immutable": false, "source_digest": m.src_dig, "prepared_digest": m.prep_dig, "kind": b.kind().as_str(),
        "agents": b.agents().iter().map(|a| &a.id).collect::<Vec<_>>(), "skills": rids(b.skills()), "commands": rids(b.commands()), "tools": rids(b.tools()),
        "mcp": rids(b.mcp()), "hooks": rids(b.hooks()), "extensions": rids(b.extensions()),
        "schemas": cat.bundle_schemas(id).iter().map(|s| json!({"scheme": s.scheme, "tool": s.tool, "writable": s.writable})).collect::<Vec<_>>(),
        "apis": cat.bundle_apis(id).iter().map(|a| json!({"id": a.id, "method": a.method.to_string(), "scope": a.scope.to_string(), "path": a.path.as_str(), "description": a.description})).collect::<Vec<_>>(),
        "permission_modes": cat.bundle_permission_modes(id).iter().map(|pm| json!({"id": pm.id, "title": pm.title, "description": pm.description})).collect::<Vec<_>>(),
        "process": cat.bundle_process(id).map(|p| json!({"kind": p.kind.as_str(), "command": p.command})),
    });
    if is_json {
        return print_json(&doc);
    }
    let (pkg, sep, mut out) = (
        m.origin == "package",
        if m.origin == "package" { ": " } else { "=" },
        String::new(),
    );
    let mut kv = |k: &str, v: &str| {
        let _ = writeln!(out, "{k}{sep}{v}");
    };
    if pkg {
        kv("format", m.format);
    }
    for (k, v) in [
        ("name", id.as_str()),
        ("version", &b.identity().version),
        ("publisher", &b.identity().publisher),
        ("origin", m.origin),
    ] {
        kv(k, v);
    }
    if let Some(s) = m.scope {
        kv("scope", s);
    }
    kv("trust_tier", m.tier);
    if !pkg {
        kv("format", m.format);
    }
    if let Some(p) = &m.path {
        kv("path", p);
    }
    kv("state", m.state);
    kv("immutable", "false");
    if let Some(d) = &m.src_dig {
        kv("source_digest", d);
    }
    kv("prepared_digest", m.prep_dig);
    kv("kind", b.kind().as_str());
    for (k, f) in [
        ("agent", "agents"),
        ("skill", "skills"),
        ("command", "commands"),
        ("tool", "tools"),
        ("mcp", "mcp"),
        ("hook", "hooks"),
        ("extension", "extensions"),
    ] {
        for item in doc[f].as_array().into_iter().flatten() {
            kv(k, item.as_str().unwrap_or_default());
        }
    }
    for s in cat.bundle_schemas(id) {
        let _ = writeln!(
            out,
            "schema{sep}{} tool={} writable={}",
            s.scheme, s.tool, s.writable
        );
    }
    if let Some(p) = cat.bundle_process(id) {
        let _ = writeln!(
            out,
            "process{sep}{} command={}",
            p.kind.as_str(),
            p.command.join(" ")
        );
    }
    for a in cat.bundle_apis(id) {
        let _ = write!(
            out,
            "api{sep}{} {} {} id={}",
            a.method, a.scope, a.path, a.id
        );
        if let Some(s) = &a.request_schema {
            let _ = write!(out, " request_schema={s}");
        }
        if let Some(s) = &a.response_schema {
            let _ = write!(out, " response_schema={s}");
        }
        if !a.description.is_empty() {
            let _ = write!(out, " description={}", a.description);
        }
        out.push('\n');
    }
    for pm in cat.bundle_permission_modes(id) {
        let _ = write!(out, "permission_mode{sep}{id}/{} title={}", pm.id, pm.title);
        if !pm.description.is_empty() {
            let _ = write!(out, " description={}", pm.description);
        }
        out.push('\n');
    }
    print!("{out}");
    Ok(())
}
pub(super) fn info_file(pkg: &Path, json: bool) -> anyhow::Result<()> {
    let ins = bundle_admin::inspect_installable(pkg)?;
    print_info(
        &ins.prepared,
        InfoMeta {
            origin: "package",
            scope: None,
            tier: "local",
            format: "public-v1",
            path: None,
            state: "inspected",
            src_dig: Some(hex::encode(ins.source_digest)),
            prep_dig: ins.prepared.digest(),
        },
        json,
    )
}
pub(super) fn format_schema_rows(schemas: &[crate::bundle::PreparedSchema]) -> String {
    let mut out = String::from("SCHEME TOOL WRITABLE\n");
    for s in schemas {
        let _ = writeln!(out, "{} {} {}", s.scheme, s.tool, s.writable);
    }
    out
}

pub(super) async fn install_dispatch(
    package: Option<PathBuf>,
    claude: Option<PathBuf>,
    sigstore: Option<PathBuf>,
    opts: &RegOpts<'_>,
) -> anyhow::Result<()> {
    check(
        sigstore.is_none()
            || (opts.scope == WriteScope::User && package.is_some() && claude.is_none()),
        "--sigstore requires a user-scope .hyabundle install",
    )?;
    match (package, claude) {
        (Some(pkg), None) => {
            let public = bundle_admin::inspect_installable(&pkg)?;
            let prov = sigstore
                .as_deref()
                .map(|s| bundle_admin::verify_install_provenance(&pkg, s, &public))
                .transpose()?;
            install_inspected(public, prov, opts).await
        }
        (None, Some(src)) => {
            let staged = stage_claude_source(&src).await?;
            let res = match bundle_admin::inspect_installable(&staged) {
                Ok(pub_) => install_inspected(pub_, None, opts).await,
                Err(e) => Err(e.into()),
            };
            let _ = fs::remove_file(&staged);
            res
        }
        (Some(_), Some(_)) => bail!("install accepts either a package or --claude, not both"),
        (None, None) => bail!("install requires a bundle package or --claude"),
    }
}
async fn prove_activation(
    db: &str,
    scope: WriteScope,
    id: &str,
    digest: &str,
    fb: &FindBackend,
) -> anyhow::Result<()> {
    let disabled = match bundle_admin::existing_registry().await? {
        Some(r) => r.disabled_bundle_ids().await?.contains(id),
        None => false,
    };
    let Some(found) = fb(db).await else {
        println!(
            "activation: {}",
            if disabled {
                "installed, disabled".into()
            } else {
                format!("no backend runs for {db}; it loads when one starts")
            }
        );
        return Ok(());
    };
    let dir = match scope {
        WriteScope::User => String::new(),
        WriteScope::Project => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    let body = post_refresh(&found.url, &dir)
        .await
        .map_err(|e| anyhow::anyhow!("installed but not activated: {e}"))?;
    report_refresh_errors(Some(id), &body.errors)
        .map_err(|e| anyhow::anyhow!("installed but not activated: {e}"))?;
    if disabled {
        println!("activation: installed, disabled");
        return Ok(());
    }
    if body
        .bundles
        .iter()
        .any(|b| b.id == id && b.prepared_digest == digest)
    {
        let idle = body.session_idle_secs.map_or_else(
            || "the configured idle period".into(),
            |s| format!("{s}s idle"),
        );
        println!(
            "activation: published in the backend (pid {}). Stateless bundles take effect in new sessions now and in existing sessions after /reload or {idle}",
            found.pid
        );
        return Ok(());
    }
    if scope == WriteScope::Project && body.scope == "directory" {
        println!(
            "activation: {dir} is not inside a registered Project; add it to a Project to activate"
        );
        return Ok(());
    }
    bail!(
        "installed but not activated: backend (pid {}) does not publish {id}",
        found.pid
    )
}
pub(super) async fn preview_install(
    public: &PublicPackageInspection,
    policy: NamespaceInstallPolicy,
    scope: WriteScope,
    reg: Option<&BundleRegistry>,
) -> anyhow::Result<InstallPreview> {
    let resv = bundle_admin::reserved_agent_ids();
    match scope {
        WriteScope::User => {
            let plan = if let Some(r) = reg {
                r.plan_install(&resv, policy, &bundle_admin::install_candidate(public))
                    .await
                    .map_err(bundle_admin::store_error)?
            } else {
                let [inc] = public.prepared.bundles() else {
                    bail!("package must contain one bundle");
                };
                crate::app::bundle_registry::check_reserved_agents(inc, &resv)?;
                BundleInstallPlan {
                    action: BundleInstallAction::Install,
                    displaced: Vec::new(),
                }
            };
            Ok(InstallPreview {
                target: crate::app::bundle_registry_path().display().to_string(),
                action: plan.action,
                displaced: plan.displaced,
            })
        }
        WriteScope::Project => {
            let plan = plan_project_install(&project_dir()?, &public.files, &resv, policy)
                .map_err(bundle_admin::project_error)?;
            Ok(InstallPreview {
                target: plan.target.display().to_string(),
                action: plan.action,
                displaced: plan
                    .displaced
                    .iter()
                    .map(|b| b.bundle_id().into())
                    .collect(),
            })
        }
    }
}
async fn confirm_and_run_self_check(
    public: &PublicPackageInspection,
    sum: &str,
    yes: bool,
    r: impl std::io::BufRead,
    w: impl std::io::Write,
) -> anyhow::Result<SelfCheck> {
    confirm_from(sum, "install", yes, r, w)?;
    bundle_admin::run_install_check(public).await
}
async fn install_inspected(
    public: PublicPackageInspection,
    prov: Option<BundleInstallProvenance>,
    o: &RegOpts<'_>,
) -> anyhow::Result<()> {
    let (policy, scope, yes, db, fb) = (o.policy, o.scope, o.yes, o.db, o.fb);
    let tier = trust_tier_label(
        prov.as_ref()
            .map_or(TrustTier::Local, BundleInstallProvenance::trust_tier),
    );
    let [b] = public.prepared.bundles() else {
        bail!("package must contain one bundle");
    };
    let (id, digest) = (b.identity().clone(), b.digest().to_string());
    let mut reg = if scope == WriteScope::User {
        bundle_admin::existing_registry().await?
    } else {
        None
    };
    let prev = preview_install(&public, policy, scope, reg.as_ref()).await?;
    if prev.action == BundleInstallAction::Unchanged && prov.is_none() {
        crate::tool_loader::check_bundle_v3_compatibility(b)?;
        let cur = match &reg {
            Some(r) => r
                .snapshot_with_catalogs()
                .await?
                .bundles
                .into_iter()
                .find(|l| l.record.bundle_id == id.id)
                .map_or("local", |l| trust_tier_label(l.trust_tier)),
            None => "local",
        };
        println!(
            "unchanged {} {} scope={} trust_tier={cur}",
            id.id,
            id.version,
            scope.as_str()
        );
        return prove_activation(db, scope, &id.id, &digest, fb).await;
    }
    let act = if prev.action == BundleInstallAction::Unchanged {
        "verify and record provenance".into()
    } else {
        action_label(&prev.action)
    };
    let mut sum = format!(
        "Install {} {} ({}) into {} scope\n  target: {}\n  action: {act}\n  trust_tier: {tier}\n",
        id.id,
        id.version,
        b.kind().as_str(),
        scope.as_str(),
        prev.target
    );
    let agents: Vec<_> = b.agents().iter().map(|a| a.id.as_str()).collect();
    if !agents.is_empty() {
        let _ = writeln!(sum, "  agents: {}", agents.join(","));
    }
    if let Some(c) = b.check() {
        let _ = writeln!(sum, "  check: {}", c.command.join(" "));
    }
    for d in &prev.displaced {
        let _ = writeln!(sum, "  removes: {d} (namespace takeover)");
    }
    report_self_check(
        confirm_and_run_self_check(
            &public,
            &sum,
            yes,
            std::io::stdin().lock(),
            std::io::stderr().lock(),
        )
        .await?,
    );
    if scope == WriteScope::User && reg.is_none() {
        reg = Some(bundle_admin::open_registry().await?);
    }
    let proj = (scope == WriteScope::Project)
        .then(project_dir)
        .transpose()?;
    let target = match (&reg, &proj) {
        (Some(r), _) => InstallTarget::User(r),
        (None, Some(d)) => InstallTarget::Project(d),
        _ => bail!("user registry handle missing"),
    };
    let inst = bundle_admin::install_with_provenance(public, policy, target, prov).await?;
    let verb = match inst.action {
        BundleInstallAction::Install => "installed",
        BundleInstallAction::Replace { .. } => "replaced",
        BundleInstallAction::Unchanged => "unchanged",
    };
    match (inst.generation, inst.path) {
        (Some(g), _) => println!(
            "{verb} {} {} scope=user generation={g} trust_tier={tier}",
            id.id, id.version
        ),
        (None, Some(p)) => println!(
            "{verb} {} {} scope=project path={} trust_tier={tier}",
            id.id,
            id.version,
            p.display()
        ),
        (None, None) => println!("{verb} {} {}", id.id, id.version),
    }
    prove_activation(db, scope, &id.id, &digest, fb).await
}
pub(super) async fn remove(
    id: &str,
    scope: WriteScope,
    yes: bool,
    db: &str,
    fb: &FindBackend,
) -> anyhow::Result<()> {
    let proj = (scope == WriteScope::Project)
        .then(project_dir)
        .transpose()?;
    let sum = match &proj {
        None => {
            let Some(rec) = bundle_admin::listings(None, None)
                .await?
                .into_iter()
                .find(|r| r.id == id && r.scope == bundle_admin::SCOPE_USER)
            else {
                bundle_admin::remove(id, None).await?;
                bail!("bundle `{id}` is not installed");
            };
            format!(
                "Remove {id} {} from user scope\n  registry: {}\n",
                rec.version,
                crate::app::bundle_registry_path().display()
            )
        }
        Some(dir) => {
            let b = bundle_admin::project_bundle(dir, id)?;
            format!(
                "Remove {id} {} from project scope\n  deletes: {}\n",
                b.version(),
                b.dir().display()
            )
        }
    };
    confirm(&sum, "remove", yes)?;
    match bundle_admin::remove(id, proj.as_deref()).await? {
        Removed::User { generation } => println!("removed {id} scope=user generation={generation}"),
        Removed::Project { path } => println!("removed {id} scope=project path={}", path.display()),
    }
    refresh_daemon(db, Some(id), fb).await
}
async fn scoped_rows(
    scope: ReadScope,
    sel: Option<&crate::bundle::BuiltinBundleSelection>,
    pure: bool,
) -> anyhow::Result<Vec<Row>> {
    let pdir = (!pure).then(project_bundles_dir).flatten();
    let mut rows: Vec<_> = bundle_admin::listings(pdir.as_deref(), sel)
        .await?
        .into_iter()
        .map(to_row)
        .filter(|r| (!pure || r.scope == BUILTIN_SCOPE) && scope.admits(r.scope))
        .collect();
    rows.sort_unstable_by(|l, r| (l.name.as_bytes(), l.scope).cmp(&(r.name.as_bytes(), r.scope)));
    Ok(rows)
}
pub(super) async fn list(
    scope: ReadScope,
    sel: Option<&crate::bundle::BuiltinBundleSelection>,
    pure: bool,
    json: bool,
) -> anyhow::Result<()> {
    let rows = scoped_rows(scope, sel, pure).await?;
    if json {
        print_json(&rows.iter().map(row_json).collect::<Vec<_>>())
    } else {
        print_rows(rows.iter());
        Ok(())
    }
}
pub(super) async fn search(
    q: &str,
    scope: ReadScope,
    sel: Option<&crate::bundle::BuiltinBundleSelection>,
    inst: bool,
    pure: bool,
    json: bool,
) -> anyhow::Result<()> {
    let mut rows = scoped_rows(scope, sel, pure).await?;
    if inst {
        rows.retain(|r| r.scope != BUILTIN_SCOPE);
    }
    let needle = q.trim().to_lowercase();
    check(!needle.is_empty(), "bundle search requires a query")?;
    let hit: Vec<&Row> = rows.iter().filter(|r| r.hay.contains(&needle)).collect();
    let (out, fb) = if hit.is_empty() {
        (rows.iter().collect(), true)
    } else {
        (hit, false)
    };
    if json {
        print_json(
            &json!({ "query": q, "fallback": fb, "bundles": out.iter().map(|r| row_json(r)).collect::<Vec<_>>() }),
        )
    } else {
        if fb {
            eprintln!("hya: no bundle metadata matched `{q}`; listing every bundle instead");
        }
        print_rows(out.into_iter());
        Ok(())
    }
}
async fn resolve_scoped(id: &str, scope: ReadScope) -> anyhow::Result<Scoped> {
    let nf = || -> anyhow::Error {
        BundleRegistryError::BundleNotFound {
            bundle_id: id.into(),
        }
        .into()
    };
    match scope {
        ReadScope::Builtin => Err(nf()),
        ReadScope::Project => Ok(Scoped::Project(Box::new(bundle_admin::project_bundle(
            &project_dir()?,
            id,
        )?))),
        ReadScope::User => installed_record_if_exists(id)
            .await?
            .map(|(l, e)| Scoped::User(Box::new(l), e))
            .ok_or_else(nf),
        ReadScope::All => {
            if let Ok(b) = find_project_bundle(&project_dir()?, id) {
                return Ok(Scoped::Project(Box::new(b)));
            }
            installed_record_if_exists(id)
                .await?
                .map(|(l, e)| Scoped::User(Box::new(l), e))
                .ok_or_else(nf)
        }
    }
}
pub(super) async fn info(id: &str, scope: ReadScope, json: bool) -> anyhow::Result<()> {
    match resolve_scoped(id, scope).await? {
        Scoped::Project(b) => print_info(
            b.prepared(),
            InfoMeta {
                origin: "project",
                scope: Some("project"),
                tier: "local",
                format: "source",
                path: Some(b.dir().display().to_string()),
                state: "active",
                src_dig: None,
                prep_dig: b.prepared().digest(),
            },
            json,
        ),
        Scoped::User(l, en) => print_info(
            &l.prepared,
            InfoMeta {
                origin: "installed",
                scope: Some("user"),
                tier: trust_tier_label(l.trust_tier),
                format: "public-v1",
                path: None,
                state: if en { "active" } else { "disabled" },
                src_dig: Some(hex::encode(l.record.source_digest)),
                prep_dig: &l.record.prepared_digest,
            },
            json,
        ),
    }
}
pub(super) async fn schema(name: &str, scope: ReadScope, is_json: bool) -> anyhow::Result<()> {
    let rows = if name.ends_with(".hyabundle") && Path::new(name).is_file() {
        let p = bundle_admin::inspect_installable(Path::new(name))?;
        let [b] = p.prepared.bundles() else {
            bail!("package must contain one bundle");
        };
        p.prepared.bundle_schemas(&b.identity().id).to_vec()
    } else {
        match resolve_scoped(name, scope).await? {
            Scoped::Project(b) => b.prepared().bundle_schemas(name).to_vec(),
            Scoped::User(l, _) => l.prepared.bundle_schemas(name).to_vec(),
        }
    };
    if is_json {
        print_json(
            &rows
                .iter()
                .map(|s| json!({"scheme": s.scheme, "tool": s.tool, "writable": s.writable}))
                .collect::<Vec<_>>(),
        )
    } else {
        print!("{}", format_schema_rows(&rows));
        Ok(())
    }
}
async fn user_records() -> anyhow::Result<BTreeMap<String, BundleRegistryRecord>> {
    let Some(r) = bundle_admin::existing_registry().await? else {
        return Ok(BTreeMap::new());
    };
    Ok(r.snapshot()
        .await?
        .bundles
        .into_iter()
        .map(|r| (r.bundle_id.clone(), r))
        .collect())
}
pub(super) async fn reg_manage(cmd: RegistryCommand) -> anyhow::Result<()> {
    let cfg = RegistryConfig::load()?;
    match cmd {
        RegistryCommand::List { json } => {
            let e = cfg.entries();
            if json {
                print_json(&e)?;
            } else {
                for r in e {
                    println!("{} {}", r.name, r.url);
                }
            }
        }
        RegistryCommand::Add { name, url } => cfg.upsert(RegistryEntry { name, url })?,
        RegistryCommand::Remove { name } => cfg.remove(&name)?,
        RegistryCommand::Refresh { name } => {
            for c in cfg.clients(name.as_deref())? {
                println!("{}: {} bundles", c.name(), c.index().await?.bundles.len());
            }
        }
    }
    Ok(())
}
pub(super) async fn reg_search(
    q: &str,
    reg: Option<&str>,
    inst: bool,
    scope: ReadScope,
    is_json: bool,
) -> anyhow::Result<()> {
    let mut ids = BTreeSet::new();
    if scope.admits("user") {
        ids.extend(user_records().await?.into_keys());
    }
    if scope.admits("project") {
        for e in try_project_bundles(&project_dir()?)?.into_iter().flatten() {
            ids.insert(e.bundle_id().into());
        }
    }
    let (needle, mut rows) = (q.trim().to_lowercase(), Vec::new());
    for c in RegistryConfig::load()?.clients(reg)? {
        for e in c.index().await?.bundles {
            let present = ids.contains(&e.id);
            if (!inst || present)
                && [&e.id, &e.summary]
                    .into_iter()
                    .chain(&e.tags)
                    .chain(&e.capabilities)
                    .any(|v| v.to_lowercase().contains(&needle))
            {
                rows.push((e, present, c.name().to_owned()));
            }
        }
    }
    if is_json {
        print_json(&rows.iter().map(|(e, p, rn)| json!({"name": e.id, "version": e.latest_version, "runtime": e.runtime_kind, "trust": e.trust_tier, "installed": p, "registry": rn})).collect::<Vec<_>>())
    } else {
        println!("NAME VERSION RUNTIME TRUST INSTALLED REGISTRY");
        for (e, p, rn) in rows {
            println!(
                "{} {} {} {} {} {}",
                e.id,
                e.latest_version,
                e.runtime_kind,
                e.trust_tier,
                if p { "yes" } else { "no" },
                rn
            );
        }
        Ok(())
    }
}
pub(super) async fn reg_info(id: &str, reg: Option<&str>) -> anyhow::Result<()> {
    print_json(
        &find_bundle(&RegistryConfig::load()?.clients(reg)?, id)
            .await?
            .1,
    )
}
pub(super) async fn install_git(
    git: &str,
    reg: Option<&str>,
    auto_tc: bool,
    o: &RegOpts<'_>,
) -> anyhow::Result<()> {
    let target = ArtifactTarget::current()?;
    let bytes = source_build::build(
        &source_build::git_recipe(git)?,
        &RegistryConfig::load()?.clients(reg)?,
        &BuildOptions {
            target: &target,
            rustc: crate::version::RUSTC,
            yes: o.yes,
            auto_toolchain: auto_tc,
            abi_sdk_override: None,
        },
    )
    .await?;
    install_inspected(bundle_admin::stage_and_inspect(&bytes)?, None, o).await
}
async fn install_selected_list(
    bundles: Vec<SelectedBundle>,
    installed: &BTreeMap<String, BundleRegistryRecord>,
    req_off: bool,
    target: &ArtifactTarget,
    auto_tc: bool,
    o: &RegOpts<'_>,
) -> anyhow::Result<()> {
    let (bo, mut ready) = (
        BuildOptions {
            target,
            rustc: crate::version::RUSTC,
            yes: o.yes,
            auto_toolchain: auto_tc,
            abi_sdk_override: None,
        },
        Vec::new(),
    );
    for b in bundles {
        let strict = req_off
            || b.registry.is_official()
            || installed
                .get(&b.manifest.id)
                .is_some_and(|r| r.trust_tier == TrustTier::Official);
        if let Some(art) = &b.artifact {
            let (id, ver) = (&b.manifest.id, &b.version.version);
            if !strict
                && b.manifest.trust_tier != "official"
                && art.sigstore_bundle_url.is_none()
                && installed.get(id).is_some_and(|ex| {
                    ex.version == *ver
                        && hex::encode(ex.source_digest).eq_ignore_ascii_case(&art.sha256)
                })
            {
                b.registry.check_artifact(id, art, false).await?;
                println!("unchanged {id} {ver}");
                continue;
            }
        }
        let (bytes, prov) = b.acquire(&bo, strict).await?;
        let pub_ = bundle_admin::stage_and_inspect(&bytes)?;
        if b.artifact.is_some() {
            b.check_bundle_identity(&pub_.prepared.bundles()[0])?;
        }
        ready.push((pub_, prov));
    }
    for (pub_, prov) in ready {
        install_inspected(pub_, prov.filter(|_| o.scope == WriteScope::User), o).await?;
    }
    Ok(())
}
pub(super) async fn reg_install(
    spec: Option<BundleSpec>,
    profile: Option<&str>,
    reg: Option<&str>,
    from_src: bool,
    auto_tc: bool,
    o: &RegOpts<'_>,
) -> anyhow::Result<()> {
    let (mut clients, mut req_off) = (RegistryConfig::load()?.clients(reg)?, o.require_official);
    let roots = if let Some(name) = profile {
        let (pos, prof) = find_profile(&clients, name).await?;
        let origin = clients.remove(pos);
        req_off |= origin.is_official();
        clients.insert(0, origin);
        prof.bundles
            .iter()
            .map(|s| s.parse())
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        vec![spec.context("expected a bundle ID")?]
    };
    let (installed, target) = (
        if o.scope == WriteScope::User {
            user_records().await?
        } else {
            BTreeMap::new()
        },
        ArtifactTarget::current()?,
    );
    let bundles = resolve_selected(&clients, &roots, &target, from_src)
        .await
        .map_err(|e| {
            if let Some(RegistryError::NoMatchingNativeArtifact {
                bundle_id,
                version,
                has_source_recipe: true,
                ..
            }) = e.downcast_ref()
            {
                let h = format!("{e}; try hya bundle install {bundle_id}@{version} --from-source");
                return e.context(h);
            }
            e
        })?;
    install_selected_list(bundles, &installed, req_off, &target, auto_tc, o).await
}
pub(super) async fn reg_upgrade(
    id: Option<&str>,
    reg: Option<&str>,
    o: &RegOpts<'_>,
) -> anyhow::Result<()> {
    let installed = user_records().await?;
    if let Some(i) = id {
        check(
            installed.contains_key(i),
            format!("bundle {i} is not installed"),
        )?;
    }
    let (target, clients, mut roots) = (
        ArtifactTarget::current()?,
        RegistryConfig::load()?.clients(reg)?,
        Vec::new(),
    );
    for rec in installed
        .values()
        .filter(|r| id.is_none_or(|i| i == r.bundle_id))
    {
        let (_, man) = match find_bundle(&clients, &rec.bundle_id).await {
            Err(e)
                if id.is_none()
                    && matches!(e.downcast_ref(), Some(RegistryError::BundleNotFound(_))) =>
            {
                continue;
            }
            r => r?,
        };
        let (ver, art) = match select(&man, None, &target) {
            Err(e)
                if matches!(
                    e.downcast_ref(),
                    Some(RegistryError::NoMatchingNativeArtifact { .. })
                ) || (id.is_none()
                    && matches!(
                        e.downcast_ref(),
                        Some(RegistryError::RetiredNativeArtifact(_))
                    )) =>
            {
                eprintln!("{e}");
                continue;
            }
            r => r?,
        };
        let (ver, cur): (Version, Version) = (ver.version.parse()?, rec.version.parse()?);
        if hex::encode(rec.source_digest).eq_ignore_ascii_case(&art.sha256) {
            continue;
        }
        let abi_up = ver == cur
            && art.abi_major == Some(3)
            && crate::app::bundle_registry::native_abi_major(
                &PreparedCatalog::decode(&rec.prepared_bytes, &rec.prepared_digest)?.bundles()[0],
            )
            .is_some_and(|m| matches!(m, 1 | 2));
        if ver > cur || abi_up {
            roots.push(BundleSpec {
                id: rec.bundle_id.clone(),
                version: Some(ver),
            });
        }
    }
    if roots.is_empty() {
        println!("no bundle upgrades available");
        return Ok(());
    }
    let bundles = resolve_selected(&clients, &roots, &target, false).await?;
    install_selected_list(bundles, &installed, o.require_official, &target, false, o).await
}

#[cfg(test)]
mod tests;
