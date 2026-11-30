//! `hya bundle schema`: the URI-scheme extensions a bundle declares.

use std::path::Path;

use crate::project_install::{ProjectBundle, find_project_bundle};
use anyhow::Context as _;
use hya_app::bundle_registry::BundleRegistryError;
use hya_bundle::PreparedCatalog;

use super::{ScopeFilter, installed_record_if_exists, project_dir};
use crate::admin as bundle_admin;

/// Print the URI-scheme extensions one bundle declares, one
/// `SCHEME TOOL WRITABLE` row each (or JSON array when `json` is true).
///
/// `name` is a bundle id resolved like `info` (preset, project, user, then
/// first-party, or only the named scope), or a `.hyabundle` package file,
/// which is inspected without installing it.
pub(super) async fn schema(
    name: &str,
    filter: Option<ScopeFilter>,
    json: bool,
) -> anyhow::Result<()> {
    let as_file = Path::new(name);
    if name.ends_with(".hyabundle") && as_file.is_file() {
        bundle_admin::validate_package_path(as_file)?;
        let public = bundle_admin::inspect_package(as_file)?;
        let [bundle] = public.prepared.bundles() else {
            anyhow::bail!("public package must contain exactly one bundle");
        };
        print_schema_rows(public.prepared.bundle_schemas(&bundle.identity().id), json)?;
        return Ok(());
    }
    let not_found = || -> anyhow::Error {
        BundleRegistryError::BundleNotFound {
            bundle_id: name.to_string(),
        }
        .into()
    };
    let project = || -> anyhow::Result<Option<ProjectBundle>> {
        Ok(find_project_bundle(&project_dir()?, name).ok())
    };
    let installed = || async {
        Ok::<_, anyhow::Error>(
            installed_record_if_exists(name)
                .await?
                .map(|(loaded, _)| loaded.prepared),
        )
    };
    let prepared: PreparedCatalog = match filter {
        Some(ScopeFilter::Builtin) => return print_builtin_schema(name, json),
        Some(ScopeFilter::Project) => {
            let bundle = project()?.ok_or_else(not_found)?;
            print_schema_rows(bundle.prepared().bundle_schemas(name), json)?;
            return Ok(());
        }
        Some(ScopeFilter::User) => installed().await?.ok_or_else(not_found)?,
        None => {
            let builtin = hya_bundle::FIRST_PARTY_BUNDLES.contains(&name);
            let preset = hya_app::trusted_preset_inventory()
                .context("decode trusted presets")?
                .iter()
                .any(|preset| preset.id == name);
            if preset {
                return print_builtin_schema(name, json);
            }
            if let Some(bundle) = project()? {
                print_schema_rows(bundle.prepared().bundle_schemas(name), json)?;
                return Ok(());
            }
            match installed().await? {
                Some(prepared) => prepared,
                None if builtin => return print_builtin_schema(name, json),
                None => return Err(not_found()),
            }
        }
    };
    print_schema_rows(prepared.bundle_schemas(name), json)
}

/// Print a builtin (preset or first-party) bundle's declared schemas.
fn print_builtin_schema(bundle_id: &str, json: bool) -> anyhow::Result<()> {
    if !hya_bundle::FIRST_PARTY_BUNDLES.contains(&bundle_id)
        && !hya_app::trusted_preset_inventory()
            .context("decode trusted presets")?
            .iter()
            .any(|preset| preset.id == bundle_id)
    {
        return Err(BundleRegistryError::BundleNotFound {
            bundle_id: bundle_id.to_string(),
        }
        .into());
    }
    let catalog = hya_bundle::first_party_bundle(bundle_id)
        .with_context(|| format!("load builtin bundle {bundle_id}"))?;
    print_schema_rows(catalog.bundle_schemas(bundle_id), json)
}

fn print_schema_rows(schemas: &[hya_bundle::PreparedSchema], json: bool) -> anyhow::Result<()> {
    if json {
        let rows: Vec<serde_json::Value> = schemas
            .iter()
            .map(|schema| {
                serde_json::json!({
                    "scheme": schema.scheme,
                    "tool": schema.tool,
                    "writable": schema.writable,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print!("{}", format_schema_rows(schemas));
    }
    Ok(())
}

pub(super) fn format_schema_rows(schemas: &[hya_bundle::PreparedSchema]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("SCHEME TOOL WRITABLE\n");
    for schema in schemas {
        let _ = writeln!(out, "{} {} {}", schema.scheme, schema.tool, schema.writable);
    }
    out
}
