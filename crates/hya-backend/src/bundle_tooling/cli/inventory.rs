//! `hya bundle list`, `search`, and `info`.

use std::path::Path;

use crate::app::bundle_registry::BundleRegistryError;
use crate::bundle_tooling::project_install::{ProjectBundle, find_project_bundle};
use crate::server::BundleListing;
use hya_bundle::Bundle;

use super::{
    Scope, ScopeFilter, hex_digest, installed_record_if_exists, project_bundles_dir, project_dir,
};
use crate::bundle_tooling::admin as bundle_admin;

pub(super) fn info_file(package: &Path, json: bool) -> anyhow::Result<()> {
    package_info(&inspect(package)?).print(json)
}

fn inspect(package: &Path) -> anyhow::Result<crate::bundle_tooling::PublicPackageInspection> {
    bundle_admin::validate_package_path(package)?;
    Ok(bundle_admin::inspect_package(package)?)
}

fn package_info(inspection: &crate::bundle_tooling::PublicPackageInspection) -> Info<'_> {
    Info {
        catalog: &inspection.prepared,
        origin: "package",
        scope: None,
        trust_tier: "local",
        format: "public-v1",
        path: None,
        state: "inspected",
        source_digest: Some(hex_digest(&inspection.source_digest)),
        prepared_digest: inspection.prepared.digest(),
    }
}

/// Every bundle across scopes as a `bundle list` row plus its search
/// metadata ([`bundle_admin::listings`]: project bundles shadow
/// user-installed ones by id or namespace). Shared by `list` and `search`
/// so both always cover the same bundles.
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
        let rows: Vec<serde_json::Value> =
            entries.iter().map(|entry| entry.row.to_json()).collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print_list_rows(entries.iter().map(|entry| &entry.row));
    }
    Ok(())
}

/// Scope label retained for legacy inventory rows.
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
    installed: bool,
    pure: bool,
    json: bool,
) -> anyhow::Result<()> {
    let mut entries = scoped_entries(filter, selection, pure).await?;
    if installed {
        entries.retain(|entry| entry.row.scope != BUILTIN_SCOPE);
    }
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
        Some(ScopeFilter::Builtin) => return Err(not_found()),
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
    if let Ok(bundle) = find_project_bundle(&project_dir()?, bundle_id) {
        info_project(&bundle, json)?;
        return Ok(());
    }
    if info_installed(bundle_id, json).await? {
        return Ok(());
    }
    Err(not_found())
}

async fn info_installed(bundle_id: &str, json: bool) -> anyhow::Result<bool> {
    let Some((loaded, enabled)) = installed_record_if_exists(bundle_id).await? else {
        return Ok(false);
    };
    Info {
        catalog: &loaded.prepared,
        origin: "installed",
        scope: Some("user"),
        trust_tier: crate::app::bundle_registry::trust_tier_label(loaded.trust_tier),
        format: "public-v1",
        path: None,
        state: if enabled { "active" } else { "disabled" },
        source_digest: Some(hex_digest(&loaded.record.source_digest)),
        prepared_digest: &loaded.record.prepared_digest,
    }
    .print(json)?;
    Ok(true)
}

fn info_project(bundle: &ProjectBundle, json: bool) -> anyhow::Result<()> {
    Info {
        catalog: bundle.prepared(),
        origin: "project",
        scope: Some("project"),
        trust_tier: "local",
        format: "source",
        path: Some(bundle.dir().display().to_string()),
        state: "active",
        source_digest: None,
        prepared_digest: bundle.prepared().digest(),
    }
    .print(json)
}

/// One `bundle info` subject: its prepared catalog plus where it came from.
struct Info<'a> {
    catalog: &'a hya_bundle::PreparedCatalog,
    origin: &'static str,
    scope: Option<&'static str>,
    trust_tier: &'a str,
    format: &'static str,
    path: Option<String>,
    state: &'static str,
    source_digest: Option<String>,
    prepared_digest: &'a str,
}

impl Info<'_> {
    fn print(&self, json: bool) -> anyhow::Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(&self.json())?);
        } else {
            print!("{}", self.text());
        }
        Ok(())
    }

    fn bundle(&self) -> &Bundle {
        &self.catalog.bundles()[0]
    }

    fn json(&self) -> serde_json::Value {
        let bundle = self.bundle();
        let identity = bundle.identity();
        let id = &identity.id;
        serde_json::json!({
            "name": id,
            "version": identity.version,
            "publisher": identity.publisher,
            "origin": self.origin,
            "scope": self.scope,
            "format": self.format,
            "path": self.path,
            "state": self.state,
            "immutable": false,
            "source_digest": self.source_digest,
            "prepared_digest": self.prepared_digest,
            "kind": bundle.kind().as_str(),
            "agents": bundle.agents().iter().map(|a| &a.id).collect::<Vec<_>>(),
            "skills": bundle.skills().iter().map(|s| &s.stable_id).collect::<Vec<_>>(),
            "commands": bundle.commands().iter().map(|c| &c.stable_id).collect::<Vec<_>>(),
            "tools": bundle.tools().iter().map(|t| &t.stable_id).collect::<Vec<_>>(),
            "mcp": bundle.mcp().iter().map(|m| &m.stable_id).collect::<Vec<_>>(),
            "hooks": bundle.hooks().iter().map(|h| &h.stable_id).collect::<Vec<_>>(),
            "extensions": bundle.extensions().iter().map(|e| &e.stable_id).collect::<Vec<_>>(),
            "schemas": self.catalog.bundle_schemas(id).iter().map(|s| serde_json::json!({
                "scheme": s.scheme, "tool": s.tool, "writable": s.writable
            })).collect::<Vec<_>>(),
            "process": self.catalog.bundle_process(id).map(|p| serde_json::json!({
                "kind": p.kind.as_str(), "command": p.command
            })),
            "apis": self.catalog.bundle_apis(id).iter().map(|a| serde_json::json!({
                "id": a.id, "method": a.method.to_string(), "scope": a.scope.to_string(),
                "path": a.path.as_str(), "description": a.description
            })).collect::<Vec<_>>(),
            "permission_modes": self.catalog.bundle_permission_modes(id).iter().map(|m| serde_json::json!({
                "id": m.id, "title": m.title, "description": m.description
            })).collect::<Vec<_>>(),
        })
    }

    /// The text form: a package prints `key: value` lines led by `format`; installed and
    /// project bundles print `key=value`. Declaration lines print only when non-empty.
    fn text(&self) -> String {
        use std::fmt::Write as _;
        let package = self.origin == "package";
        let sep = if package { ": " } else { "=" };
        let bundle = self.bundle();
        let identity = bundle.identity();
        let id = &identity.id;
        let mut header: Vec<(&str, String)> = Vec::new();
        if package {
            header.push(("format", self.format.into()));
        }
        header.extend([
            ("name", id.to_string()),
            ("version", identity.version.to_string()),
            ("publisher", identity.publisher.to_string()),
            ("origin", self.origin.into()),
        ]);
        if let Some(scope) = self.scope {
            header.push(("scope", scope.into()));
        }
        header.push(("trust_tier", self.trust_tier.into()));
        if !package {
            header.push(("format", self.format.into()));
        }
        if let Some(path) = &self.path {
            header.push(("path", path.clone()));
        }
        header.extend([("state", self.state.into()), ("immutable", "false".into())]);
        if let Some(digest) = &self.source_digest {
            header.push(("source_digest", digest.clone()));
        }
        header.push(("prepared_digest", self.prepared_digest.into()));
        header.push(("kind", bundle.kind().as_str().into()));
        let mut out = String::new();
        for (key, value) in header {
            let _ = writeln!(out, "{key}{sep}{value}");
        }
        // Component ids in the same order and spelling as the JSON arrays.
        let json = self.json();
        for (key, field) in [
            ("agent", "agents"),
            ("skill", "skills"),
            ("command", "commands"),
            ("tool", "tools"),
            ("mcp", "mcp"),
            ("hook", "hooks"),
            ("extension", "extensions"),
        ] {
            for item in json[field].as_array().into_iter().flatten() {
                let _ = writeln!(out, "{key}{sep}{}", item.as_str().unwrap_or_default());
            }
        }
        for schema in self.catalog.bundle_schemas(id) {
            let _ = writeln!(
                out,
                "schema{sep}{} tool={} writable={}",
                schema.scheme, schema.tool, schema.writable
            );
        }
        if let Some(process) = self.catalog.bundle_process(id) {
            let _ = writeln!(
                out,
                "process{sep}{} command={}",
                process.kind.as_str(),
                process.command.join(" ")
            );
        }
        for api in self.catalog.bundle_apis(id) {
            let _ = write!(
                out,
                "api{sep}{} {} {} id={}",
                api.method, api.scope, api.path, api.id
            );
            if let Some(schema) = &api.request_schema {
                let _ = write!(out, " request_schema={schema}");
            }
            if let Some(schema) = &api.response_schema {
                let _ = write!(out, " response_schema={schema}");
            }
            if !api.description.is_empty() {
                let _ = write!(out, " description={}", api.description);
            }
            out.push('\n');
        }
        for mode in self.catalog.bundle_permission_modes(id) {
            let _ = write!(
                out,
                "permission_mode{sep}{id}/{} title={}",
                mode.id, mode.title
            );
            if !mode.description.is_empty() {
                let _ = write!(out, " description={}", mode.description);
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests;
