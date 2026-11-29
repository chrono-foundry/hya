//! `hya bundle schema`: the URI-scheme extensions a bundle declares.

use std::path::Path;

use anyhow::Context as _;
use hya_app::bundle_registry::BundleRegistryError;
use hya_app::project_bundles::{ProjectBundle, find_project_bundle};
use hya_bundle::PreparedCatalog;

use super::{Scope, installed_record_if_exists, project_dir};
use crate::admin as bundle_admin;

/// Print the URI-scheme extensions one bundle declares, one
/// `SCHEME TOOL WRITABLE` row each (header only when it declares none).
///
/// `name` is a bundle id resolved like `info` (preset, project, user, then
/// first-party, or only the named scope), or a `.hyabundle` package file,
/// which is inspected without installing it.
pub(super) async fn schema(name: &str, filter: Option<Scope>) -> anyhow::Result<()> {
    let as_file = Path::new(name);
    if name.ends_with(".hyabundle") && as_file.is_file() {
        bundle_admin::validate_package_path(as_file)?;
        let public = bundle_admin::inspect_package(as_file)?;
        let [bundle] = public.prepared.bundles() else {
            anyhow::bail!("public package must contain exactly one bundle");
        };
        print_schema_rows(public.prepared.bundle_schemas(&bundle.identity().id));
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
        Some(Scope::Project) => {
            let bundle = project()?.ok_or_else(not_found)?;
            print_schema_rows(bundle.prepared().bundle_schemas(name));
            return Ok(());
        }
        Some(Scope::User) => installed().await?.ok_or_else(not_found)?,
        None => {
            let builtin = hya_bundle::FIRST_PARTY_BUNDLES.contains(&name);
            let preset = hya_app::trusted_preset_inventory()
                .context("decode trusted presets")?
                .iter()
                .any(|preset| preset.id == name);
            if preset {
                return print_builtin_schema(name);
            }
            if let Some(bundle) = project()? {
                print_schema_rows(bundle.prepared().bundle_schemas(name));
                return Ok(());
            }
            match installed().await? {
                Some(prepared) => prepared,
                None if builtin => return print_builtin_schema(name),
                None => return Err(not_found()),
            }
        }
    };
    print_schema_rows(prepared.bundle_schemas(name));
    Ok(())
}

/// Print a builtin (preset or first-party) bundle's declared schemas.
fn print_builtin_schema(bundle_id: &str) -> anyhow::Result<()> {
    let catalog = hya_bundle::first_party_bundle(bundle_id)
        .with_context(|| format!("load builtin bundle {bundle_id}"))?;
    print_schema_rows(catalog.bundle_schemas(bundle_id));
    Ok(())
}

fn print_schema_rows(schemas: &[hya_bundle::PreparedSchema]) {
    print!("{}", format_schema_rows(schemas));
}

pub(super) fn format_schema_rows(schemas: &[hya_bundle::PreparedSchema]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("SCHEME TOOL WRITABLE\n");
    for schema in schemas {
        let _ = writeln!(out, "{} {} {}", schema.scheme, schema.tool, schema.writable);
    }
    out
}
