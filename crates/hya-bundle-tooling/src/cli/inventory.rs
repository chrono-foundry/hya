//! `hya bundle list`, `search`, and `info`.

use std::path::Path;

use crate::project_install::{ProjectBundle, find_project_bundle};
use anyhow::Context as _;
use hya_app::bundle_registry::BundleRegistryError;
use hya_bundle::Bundle;
use hya_server::BundleListing;

use super::{Scope, ScopeFilter, hex_digest, installed_record_if_exists, project_bundles_dir, project_dir};
use crate::admin as bundle_admin;

pub(super) fn info_file(package: &Path, json: bool) -> anyhow::Result<()> {
    if json {
        bundle_admin::validate_package_path(package)?;
        let inspection = bundle_admin::inspect_package(package)?;
        let [bundle] = inspection.prepared.bundles() else {
            anyhow::bail!("public package must contain exactly one bundle")
        };
        let identity = bundle.identity();
        let value = bundle_info_json(
            bundle,
            "package",
            None,
            "public-v1",
            "inspected",
            false,
            None,
            Some(hex_digest(&inspection.source_digest)),
            inspection.prepared.digest(),
            inspection.prepared.bundle_schemas(&identity.id),
            inspection.prepared.bundle_process(&identity.id),
            inspection.prepared.bundle_apis(&identity.id),
            inspection.prepared.bundle_permission_modes(&identity.id),
        );
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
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
/// metadata ([`bundle_admin::listings`]).
async fn catalog_entries(
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
    pure: bool,
) -> anyhow::Result<Vec<SearchEntry>> {
    let project_dir = (!pure).then(project_bundles_dir).flatten();
    let raw = match selection {
        Some(selection) => bundle_admin::listings_for(project_dir.as_deref(), selection).await?,
        None => bundle_admin::listings(project_dir.as_deref()).await?,
    };
    let mut rows = raw
        .into_iter()
        .map(search_entry)
        .filter(|entry| !pure || entry.row.scope == BUILTIN_SCOPE)
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        (left.row.name.as_bytes(), left.row.scope)
            .cmp(&(right.row.name.as_bytes(), right.row.scope))
    });
    Ok(rows)
}

/// Catalog entries narrowed to one scope, or all of them.
async fn scoped_entries(
    filter: Option<ScopeFilter>,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
    pure: bool,
) -> anyhow::Result<Vec<SearchEntry>> {
    let mut entries = catalog_entries(selection, pure).await?;
    entries.retain(|entry| filter.is_none_or(|scope| entry.row.scope == scope.as_str()));
    Ok(entries)
}

pub(super) async fn list(
    filter: Option<ScopeFilter>,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
    pure: bool,
    json: bool,
) -> anyhow::Result<()> {
    let entries = scoped_entries(filter, selection, pure).await?;
    if json {
        let rows: Vec<serde_json::Value> = entries
            .iter()
            .map(|entry| entry.row.to_json())
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print_list_rows(entries.iter().map(|entry| &entry.row));
    }
    Ok(())
}

/// Scope label for the bundles shipped with hya (trusted presets and
/// first-party bundles).
const BUILTIN_SCOPE: &str = "builtin";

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

impl BundleListRow {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "version": self.version,
            "agents": self.agents,
            "state": self.state,
            "kind": self.kind,
            "scope": self.scope,
        })
    }
}

/// One searchable catalog entry: the lowercased metadata a query matches
/// against and the `bundle list` row printed when it matches.
struct SearchEntry {
    haystack: String,
    row: BundleListRow,
}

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

pub(super) async fn search(
    query: &str,
    filter: Option<ScopeFilter>,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
    pure: bool,
    json: bool,
) -> anyhow::Result<()> {
    let entries = scoped_entries(filter, selection, pure).await?;
    let (rows, fallback) = filter_search_entries(&entries, query)?;
    if json {
        let json_rows: Vec<serde_json::Value> = rows.iter().map(|row| row.to_json()).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "query": query,
                "fallback": fallback,
                "bundles": json_rows,
            }))?
        );
        return Ok(());
    }
    if fallback {
        eprintln!("hya: no bundle metadata matched `{query}`; listing every bundle instead");
    }
    print_list_rows(rows.into_iter());
    Ok(())
}

pub(super) async fn info(
    bundle_id: &str,
    filter: Option<ScopeFilter>,
    json: bool,
) -> anyhow::Result<()> {
    let not_found = || -> anyhow::Error {
        BundleRegistryError::BundleNotFound {
            bundle_id: bundle_id.to_string(),
        }
        .into()
    };
    match filter {
        Some(ScopeFilter::Builtin) => {
            if info_preset(bundle_id, json)? {
                return Ok(());
            }
            return info_first_party(bundle_id, json);
        }
        Some(ScopeFilter::User) => {
            return if info_installed(bundle_id, json).await? {
                Ok(())
            } else {
                Err(not_found())
            };
        }
        Some(ScopeFilter::Project) => {
            let bundle = bundle_admin::project_bundle(&project_dir()?, bundle_id)?;
            info_project(&bundle, json)?;
            return Ok(());
        }
        None => {}
    }
    if info_preset(bundle_id, json)? {
        return Ok(());
    }
    if let Ok(bundle) = find_project_bundle(&project_dir()?, bundle_id) {
        info_project(&bundle, json)?;
        return Ok(());
    }
    if info_installed(bundle_id, json).await? {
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
        return info_first_party(bundle_id, json);
    }
    Err(not_found())
}

fn info_preset(bundle_id: &str, json: bool) -> anyhow::Result<bool> {
    let Some(preset) = hya_app::trusted_preset_inventory()
        .context("decode trusted presets")?
        .into_iter()
        .find(|preset| preset.id == bundle_id)
    else {
        return Ok(false);
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": preset.id,
                "version": preset.version,
                "origin": "preset",
                "scope": BUILTIN_SCOPE,
                "state": "active",
                "immutable": preset.immutable,
                "installable": preset.installable,
                "prepared_digest": preset.digest,
                "kind": preset.kind,
                "agents": preset.agent_ids,
                "resources": preset.resource_ids,
            }))?
        );
        return Ok(true);
    }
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
    Ok(true)
}

async fn info_installed(bundle_id: &str, json: bool) -> anyhow::Result<bool> {
    let Some((loaded, enabled)) = installed_record_if_exists(bundle_id).await? else {
        return Ok(false);
    };
    let record = &loaded.record;
    let prepared = &loaded.prepared;
    let bundle = &prepared.bundles()[0];
    let state = if enabled { "active" } else { "disabled" };
    if json {
        let value = bundle_info_json(
            bundle,
            "installed",
            Some("user"),
            "public-v1",
            state,
            false,
            None,
            Some(hex_digest(&record.source_digest)),
            &record.prepared_digest,
            prepared.bundle_schemas(bundle_id),
            prepared.bundle_process(bundle_id),
            prepared.bundle_apis(bundle_id),
            prepared.bundle_permission_modes(bundle_id),
        );
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(true);
    }
    let identity = bundle.identity();
    println!("name={}", identity.id);
    println!("version={}", identity.version);
    println!("publisher={}", identity.publisher);
    println!("origin=installed");
    println!("scope=user");
    println!("format=public-v1");
    println!("state={state}");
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

fn info_project(bundle: &ProjectBundle, json: bool) -> anyhow::Result<()> {
    let prepared = bundle.prepared();
    let prepared_bundle = bundle.bundle();
    let identity = prepared_bundle.identity();
    if json {
        let value = bundle_info_json(
            prepared_bundle,
            "project",
            Some("project"),
            "source",
            "active",
            false,
            Some(bundle.dir().display().to_string()),
            None,
            prepared.digest(),
            prepared.bundle_schemas(&identity.id),
            prepared.bundle_process(&identity.id),
            prepared.bundle_apis(&identity.id),
            prepared.bundle_permission_modes(&identity.id),
        );
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    println!("name={}", identity.id);
    println!("version={}", identity.version);
    println!("publisher={}", identity.publisher);
    println!("origin=project");
    println!("scope=project");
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
    Ok(())
}

fn info_first_party(bundle_id: &str, json: bool) -> anyhow::Result<()> {
    let catalogs = hya_app::first_party_catalogs().context("load first-party bundles")?;
    for prepared in &catalogs {
        let [bundle] = prepared.bundles() else {
            anyhow::bail!("first-party catalog must contain exactly one bundle")
        };
        if bundle.identity().id != bundle_id {
            continue;
        }
        let identity = bundle.identity();
        if json {
            let value = bundle_info_json(
                bundle,
                "first-party",
                Some(BUILTIN_SCOPE),
                &format!("prepared-v{}", bundle.format_version),
                "active",
                true,
                None,
                None,
                prepared.digest(),
                prepared.bundle_schemas(&identity.id),
                prepared.bundle_process(&identity.id),
                prepared.bundle_apis(&identity.id),
                prepared.bundle_permission_modes(&identity.id),
            );
            println!("{}", serde_json::to_string_pretty(&value)?);
            return Ok(());
        }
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

#[allow(clippy::too_many_arguments)]
fn bundle_info_json(
    bundle: &Bundle,
    origin: &str,
    scope: Option<&str>,
    format: &str,
    state: &str,
    immutable: bool,
    path: Option<String>,
    source_digest: Option<String>,
    prepared_digest: &str,
    schemas: &[hya_bundle::PreparedSchema],
    process: Option<&hya_bundle::PreparedProcessExtension>,
    apis: &[hya_bundle::PreparedApi],
    permission_modes: &[hya_bundle::PreparedPermissionMode],
) -> serde_json::Value {
    let identity = bundle.identity();
    serde_json::json!({
        "name": identity.id,
        "version": identity.version,
        "publisher": identity.publisher,
        "origin": origin,
        "scope": scope,
        "format": format,
        "path": path,
        "state": state,
        "immutable": immutable,
        "source_digest": source_digest,
        "prepared_digest": prepared_digest,
        "kind": bundle.kind().as_str(),
        "agents": bundle.agents().iter().map(|a| &a.id).collect::<Vec<_>>(),
        "skills": bundle.skills().iter().map(|s| &s.stable_id).collect::<Vec<_>>(),
        "commands": bundle.commands().iter().map(|c| &c.stable_id).collect::<Vec<_>>(),
        "tools": bundle.tools().iter().map(|t| &t.stable_id).collect::<Vec<_>>(),
        "mcp": bundle.mcp().iter().map(|m| &m.stable_id).collect::<Vec<_>>(),
        "hooks": bundle.hooks().iter().map(|h| &h.stable_id).collect::<Vec<_>>(),
        "extensions": bundle.extensions().iter().map(|e| &e.stable_id).collect::<Vec<_>>(),
        "schemas": schemas.iter().map(|s| serde_json::json!({
            "scheme": s.scheme, "tool": s.tool, "writable": s.writable
        })).collect::<Vec<_>>(),
        "process": process.map(|p| serde_json::json!({
            "kind": p.kind.as_str(), "command": p.command
        })),
        "apis": apis.iter().map(|a| serde_json::json!({
            "id": a.id, "method": a.method.to_string(), "scope": a.scope.to_string(),
            "path": a.path.as_str(), "description": a.description
        })).collect::<Vec<_>>(),
        "permission_modes": permission_modes.iter().map(|m| serde_json::json!({
            "id": m.id, "title": m.title, "description": m.description
        })).collect::<Vec<_>>(),
    })
}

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
