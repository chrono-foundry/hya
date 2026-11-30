//! `hya bundle list`, `search`, and `info`.

use std::path::Path;

use crate::project_install::{ProjectBundle, find_project_bundle};
use anyhow::Context as _;
use hya_app::bundle_registry::BundleRegistryError;
use hya_bundle::Bundle;
use hya_server::BundleListing;

use super::{Scope, hex_digest, installed_record_if_exists, project_bundles_dir, project_dir};
use crate::admin as bundle_admin;

pub(super) fn info_file(package: &Path) -> anyhow::Result<()> {
    print!("{}", format_info_file(package)?);
    Ok(())
}

fn format_info_file(package: &Path) -> anyhow::Result<String> {
    use std::fmt::Write as _;
    bundle_admin::validate_package_path(package)?;
    let inspection = bundle_admin::inspect_package(package)?;
    let [bundle] = inspection.prepared.bundles() else {
        anyhow::bail!("public package must contain exactly one bundle")
    };
    let identity = bundle.identity();
    let mut out = String::new();
    let _ = writeln!(out, "format: public-v1");
    let _ = writeln!(out, "name: {}", identity.id);
    let _ = writeln!(out, "version: {}", identity.version);
    let _ = writeln!(out, "publisher: {}", identity.publisher);
    let _ = writeln!(out, "origin: package");
    let _ = writeln!(out, "trust_tier: local");
    let _ = writeln!(out, "state: inspected");
    let _ = writeln!(out, "immutable: false");
    let _ = writeln!(
        out,
        "source_digest: {}",
        hex_digest(&inspection.source_digest)
    );
    let _ = writeln!(out, "prepared_digest: {}", inspection.prepared.digest());
    write_static_info(
        &mut out,
        bundle,
        ": ",
        inspection.prepared.bundle_schemas(&identity.id),
        inspection.prepared.bundle_process(&identity.id),
        inspection.prepared.bundle_apis(&identity.id),
        inspection.prepared.bundle_permission_modes(&identity.id),
    );
    Ok(out)
}

/// Every bundle across scopes as a `bundle list` row plus its search
/// metadata ([`bundle_admin::listings`]: project bundles shadow
/// user-installed ones by id or namespace, and first-party bundles hide
/// behind any active user or project bundle). Shared by `list` and `search`
/// so both always cover the same bundles.
async fn catalog_entries(
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
) -> anyhow::Result<Vec<SearchEntry>> {
    let raw = match selection {
        Some(selection) => {
            bundle_admin::listings_for(project_bundles_dir().as_deref(), selection).await?
        }
        None => bundle_admin::listings(project_bundles_dir().as_deref()).await?,
    };
    let mut rows = raw.into_iter().map(search_entry).collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        (left.row.name.as_bytes(), left.row.scope)
            .cmp(&(right.row.name.as_bytes(), right.row.scope))
    });
    Ok(rows)
}

/// Catalog entries narrowed to one scope, or all of them.
async fn scoped_entries(
    filter: Option<Scope>,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
) -> anyhow::Result<Vec<SearchEntry>> {
    let mut entries = catalog_entries(selection).await?;
    entries.retain(|entry| filter.is_none_or(|scope| entry.row.scope == scope.as_str()));
    Ok(entries)
}

pub(super) async fn list(
    filter: Option<Scope>,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
) -> anyhow::Result<()> {
    let entries = scoped_entries(filter, selection).await?;
    print_list_rows(entries.iter().map(|entry| &entry.row));
    Ok(())
}

/// Scope label for the bundles shipped with hya (trusted presets and
/// first-party bundles).
const BUILTIN_SCOPE: &str = "builtin";

/// One listed bundle as a CLI row plus its lowercased search metadata: the
/// bundle id and every agent, skill, and tool id it declares. An unreadable
/// registry row keeps only its id and version.
fn search_entry(listing: BundleListing) -> SearchEntry {
    let components = &listing.components;
    let mut haystack = listing.id.to_lowercase();
    for id in components
        .agents
        .iter()
        .chain(&components.skills)
        .chain(&components.tools)
    {
        haystack.push('\n');
        haystack.push_str(&id.to_lowercase());
    }
    let unreadable = listing.state == "unreadable";
    let dash = || "-".to_string();
    SearchEntry {
        haystack,
        row: BundleListRow {
            agents: if unreadable {
                dash()
            } else {
                components.agents.join(",")
            },
            kind: if unreadable { dash() } else { listing.kind },
            state: if unreadable {
                if listing.enabled {
                    "unreadable (reinstall)"
                } else {
                    "disabled, unreadable (reinstall)"
                }
                .to_string()
            } else {
                listing.state
            },
            scope: match listing.scope.as_str() {
                bundle_admin::SCOPE_USER => Scope::User.as_str(),
                bundle_admin::SCOPE_PROJECT => Scope::Project.as_str(),
                _ => BUILTIN_SCOPE,
            },
            name: listing.id,
            version: listing.version,
        },
    }
}

/// One `bundle list` row: NAME VERSION AGENT STATE KIND SCOPE.
struct BundleListRow {
    name: String,
    version: String,
    agents: String,
    state: String,
    kind: String,
    scope: &'static str,
}

/// One searchable catalog entry: the lowercased metadata a query matches
/// against and the `bundle list` row printed when it matches.
struct SearchEntry {
    haystack: String,
    row: BundleListRow,
}

/// Print the `bundle list` header plus one line per row.
fn print_list_rows<'a>(rows: impl Iterator<Item = &'a BundleListRow>) {
    print!("{}", format_list_rows(rows));
}

fn format_list_rows<'a>(rows: impl Iterator<Item = &'a BundleListRow>) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("NAME VERSION AGENT STATE KIND SCOPE\n");
    for row in rows {
        let _ = writeln!(
            out,
            "{} {} {} {} {} {}",
            row.name, row.version, row.agents, row.state, row.kind, row.scope
        );
    }
    out
}

/// Filter `entries` by case-insensitive substring; returns `(rows, fallback_used)`.
fn filter_search_entries<'a>(
    entries: &'a [SearchEntry],
    query: &str,
) -> anyhow::Result<(Vec<&'a BundleListRow>, bool)> {
    let needle = query.trim().to_lowercase();
    anyhow::ensure!(!needle.is_empty(), "bundle search requires a query");
    let matched: Vec<&BundleListRow> = entries
        .iter()
        .filter(|entry| entry.haystack.contains(needle.as_str()))
        .map(|entry| &entry.row)
        .collect();
    if matched.is_empty() {
        Ok((entries.iter().map(|entry| &entry.row).collect(), true))
    } else {
        Ok((matched, false))
    }
}

/// Search every scope (or one, with `--user`/`--project`): a
/// case-insensitive substring query over bundle ids, agent ids, and skill ids
/// prints matching bundles as `bundle list` rows, with the same scope and
/// state `list` reports. When no metadata matches — a query naming a
/// subcommand like `schema` rather than bundle metadata — every bundle in the
/// searched scope prints instead and the fallback is explained on stderr.
pub(super) async fn search(
    query: &str,
    filter: Option<Scope>,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
    installed: bool,
) -> anyhow::Result<()> {
    let mut entries = scoped_entries(filter, selection).await?;
    if installed {
        entries.retain(|entry| entry.row.scope != BUILTIN_SCOPE);
    }
    let (rows, fallback) = filter_search_entries(&entries, query)?;
    if fallback {
        eprintln!("hya: no bundle metadata matched `{query}`; listing every bundle instead");
    }
    print_list_rows(rows.into_iter());
    Ok(())
}

pub(super) async fn info(bundle_id: &str, filter: Option<Scope>) -> anyhow::Result<()> {
    let not_found = || -> anyhow::Error {
        BundleRegistryError::BundleNotFound {
            bundle_id: bundle_id.to_string(),
        }
        .into()
    };
    match filter {
        Some(Scope::User) => {
            return if info_installed(bundle_id).await? {
                Ok(())
            } else {
                Err(not_found())
            };
        }
        Some(Scope::Project) => {
            let bundle = bundle_admin::project_bundle(&project_dir()?, bundle_id)?;
            info_project(&bundle);
            return Ok(());
        }
        None => {}
    }
    if let Some(preset) = hya_app::trusted_preset_inventory()
        .context("decode trusted presets")?
        .into_iter()
        .find(|preset| preset.id == bundle_id)
    {
        println!("name={}", preset.id);
        println!("version={}", preset.version);
        println!("origin=preset");
        println!("scope={BUILTIN_SCOPE}");
        println!("state=active");
        println!("immutable={}", preset.immutable);
        println!("installable={}", preset.installable);
        println!("prepared_digest={}", preset.digest);
        println!("kind={}", preset.kind);
        for agent in preset.agent_ids {
            println!("agent={agent}");
        }
        for resource in preset.resource_ids {
            println!("resource={resource}");
        }
        return Ok(());
    }
    if let Ok(bundle) = find_project_bundle(&project_dir()?, bundle_id) {
        info_project(&bundle);
        return Ok(());
    }
    if info_installed(bundle_id).await? {
        return Ok(());
    }
    if hya_app::first_party_catalogs()
        .context("load first-party bundles")?
        .iter()
        .any(|catalog| {
            catalog
                .bundles()
                .iter()
                .any(|bundle| bundle.identity().id == bundle_id)
        })
    {
        return info_first_party(bundle_id);
    }
    Err(not_found())
}

/// Print a user-installed bundle; `false` when the registry has no such id.
async fn info_installed(bundle_id: &str) -> anyhow::Result<bool> {
    let Some((loaded, enabled)) = installed_record_if_exists(bundle_id).await? else {
        return Ok(false);
    };
    let record = &loaded.record;
    let prepared = &loaded.prepared;
    let bundle = &prepared.bundles()[0];

    let identity = bundle.identity();
    println!("name={}", identity.id);
    println!("version={}", identity.version);
    println!("publisher={}", identity.publisher);
    println!("origin=installed");
    println!("scope=user");
    println!(
        "trust_tier={}",
        hya_app::bundle_registry::trust_tier_label(loaded.trust_tier)
    );
    println!("format=public-v1");
    println!("state={}", if enabled { "active" } else { "disabled" });
    println!("immutable=false");
    println!("source_digest={}", hex_digest(&record.source_digest));
    println!("prepared_digest={}", record.prepared_digest);
    print_static_info(
        bundle,
        "=",
        prepared.bundle_schemas(bundle_id),
        prepared.bundle_process(bundle_id),
        prepared.bundle_apis(bundle_id),
        prepared.bundle_permission_modes(bundle_id),
    );
    Ok(true)
}

/// Print a project bundle read from its source directory.
fn info_project(bundle: &ProjectBundle) {
    let prepared = bundle.prepared();
    let prepared_bundle = bundle.bundle();
    let identity = prepared_bundle.identity();
    println!("name={}", identity.id);
    println!("version={}", identity.version);
    println!("publisher={}", identity.publisher);
    println!("origin=project");
    println!("scope=project");
    println!("trust_tier=local");
    println!("format=source");
    println!("path={}", bundle.dir().display());
    println!("state=active");
    println!("immutable=false");
    println!("prepared_digest={}", prepared.digest());
    print_static_info(
        prepared_bundle,
        "=",
        prepared.bundle_schemas(&identity.id),
        prepared.bundle_process(&identity.id),
        prepared.bundle_apis(&identity.id),
        prepared.bundle_permission_modes(&identity.id),
    );
}

/// Print metadata for the immutable first-party bundles.
fn info_first_party(bundle_id: &str) -> anyhow::Result<()> {
    let catalogs = hya_app::first_party_catalogs().context("load first-party bundles")?;
    for prepared in &catalogs {
        let [bundle] = prepared.bundles() else {
            anyhow::bail!("first-party catalog must contain exactly one bundle")
        };
        if bundle.identity().id != bundle_id {
            continue;
        }
        let identity = bundle.identity();
        println!("name={}", identity.id);
        println!("version={}", identity.version);
        println!("publisher={}", identity.publisher);
        println!("origin=first-party");
        println!("scope={BUILTIN_SCOPE}");
        println!("format=prepared-v{}", bundle.format_version);
        println!("state=active");
        println!("immutable=true");
        println!("prepared_digest={}", prepared.digest());
        print_static_info(
            bundle,
            "=",
            prepared.bundle_schemas(&identity.id),
            prepared.bundle_process(&identity.id),
            prepared.bundle_apis(&identity.id),
            prepared.bundle_permission_modes(&identity.id),
        );
        return Ok(());
    }
    Err(BundleRegistryError::BundleNotFound {
        bundle_id: bundle_id.to_string(),
    }
    .into())
}

/// Print the static metadata of one prepared bundle, including its declared
/// schemas, optional `extensions.process` declaration, API endpoints, and
/// mcp entries. The declaration lines print only when non-empty.
fn print_static_info(
    bundle: &Bundle,
    separator: &str,
    schemas: &[hya_bundle::PreparedSchema],
    process: Option<&hya_bundle::PreparedProcessExtension>,
    apis: &[hya_bundle::PreparedApi],
    permission_modes: &[hya_bundle::PreparedPermissionMode],
) {
    let mut out = String::new();
    write_static_info(
        &mut out,
        bundle,
        separator,
        schemas,
        process,
        apis,
        permission_modes,
    );
    print!("{out}");
}

fn write_static_info(
    out: &mut String,
    bundle: &Bundle,
    separator: &str,
    schemas: &[hya_bundle::PreparedSchema],
    process: Option<&hya_bundle::PreparedProcessExtension>,
    apis: &[hya_bundle::PreparedApi],
    permission_modes: &[hya_bundle::PreparedPermissionMode],
) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "kind{separator}{}", bundle.kind().as_str());
    for agent in bundle.agents() {
        let _ = writeln!(out, "agent{separator}{}", agent.id);
    }
    for skill in bundle.skills() {
        let _ = writeln!(out, "skill{separator}{}", skill.stable_id);
    }
    for command in bundle.commands() {
        let _ = writeln!(out, "command{separator}{}", command.stable_id);
    }
    for tool in bundle.tools() {
        let _ = writeln!(out, "tool{separator}{}", tool.stable_id);
    }
    for mcp in bundle.mcp() {
        let _ = writeln!(out, "mcp{separator}{}", mcp.stable_id);
    }
    for hook in bundle.hooks() {
        let _ = writeln!(out, "hook{separator}{}", hook.stable_id);
    }
    for extension in bundle.extensions() {
        let _ = writeln!(out, "extension{separator}{}", extension.stable_id);
    }
    for schema in schemas {
        let _ = writeln!(
            out,
            "schema{separator}{scheme} tool={tool} writable={writable}",
            scheme = schema.scheme,
            tool = schema.tool,
            writable = schema.writable
        );
    }
    if let Some(process) = process {
        let _ = writeln!(
            out,
            "process{separator}{kind} command={command}",
            kind = process.kind.as_str(),
            command = process.command.join(" ")
        );
    }
    // One line per endpoint: `api=<METHOD> <scope> <path> id=<id>` plus the
    // optional schema paths and (last, since it may contain spaces) the
    // description.
    for api in apis {
        let mut line = format!(
            "api{separator}{method} {scope} {path} id={id}",
            method = api.method,
            scope = api.scope,
            path = api.path,
            id = api.id
        );
        if let Some(schema) = &api.request_schema {
            line.push_str(&format!(" request_schema={schema}"));
        }
        if let Some(schema) = &api.response_schema {
            line.push_str(&format!(" response_schema={schema}"));
        }
        if !api.description.is_empty() {
            line.push_str(&format!(" description={}", api.description));
        }
        let _ = writeln!(out, "{line}");
    }
    // One line per mode: `permission_mode=<bundle-id>/<id> title=<title>`
    // plus (last, since it may contain spaces) the description.
    for mode in permission_modes {
        let mut line = format!(
            "permission_mode{separator}{bundle}/{id} title={title}",
            bundle = bundle.identity().id,
            id = mode.id,
            title = mode.title
        );
        if !mode.description.is_empty() {
            line.push_str(&format!(" description={}", mode.description));
        }
        let _ = writeln!(out, "{line}");
    }
}

#[cfg(test)]
mod tests;
