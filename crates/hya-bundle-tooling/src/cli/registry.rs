//! Remote registry command handlers.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;
use clap::Subcommand;
use hya_app::bundle_registry::{BundleRegistryRecord, NamespaceInstallPolicy};
use hya_bundle_trust::TrustTier;
use semver::Version;

use super::{
    FindBackend, Scope, ScopeFilter, bundle_admin, install::install_inspected, project_dir,
};
use crate::registry::{
    ArtifactTarget, BundleSpec, RegistryConfig, RegistryEntry, RegistryError, ResolvedBundle,
    find_bundle, find_profile, resolve, resolve_selected, select,
    source_build::{self, BuildOptions},
};

/// Manage named static registries.
#[derive(Subcommand)]
pub enum RegistryCommand {
    /// List effective registry names and URLs.
    List {
        /// Emit a JSON array with name and url fields.
        #[arg(long)]
        json: bool,
    },
    /// Add or replace a registry.
    Add {
        /// Local registry name.
        name: String,
        /// Registry root URL.
        url: String,
    },
    /// Remove a registry or disable the built-in official registry.
    Remove {
        /// Local registry name.
        name: String,
    },
    /// Fetch the latest index or revalidate the cached index.
    Refresh {
        /// Registry name, or all registries when omitted.
        name: Option<String>,
    },
}

pub(super) async fn manage(command: RegistryCommand) -> anyhow::Result<()> {
    let config = RegistryConfig::load()?;
    match command {
        RegistryCommand::List { json } => {
            let entries = config.entries();
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                for entry in entries {
                    println!("{} {}", entry.name, entry.url);
                }
            }
        }
        RegistryCommand::Add { name, url } => config.upsert(RegistryEntry { name, url })?,
        RegistryCommand::Remove { name } => config.remove(&name)?,
        RegistryCommand::Refresh { name } => {
            for client in config.clients(name.as_deref())? {
                let index = client.index().await?;
                println!("{}: {} bundles", client.name(), index.bundles.len());
            }
        }
    }
    Ok(())
}

async fn user_records() -> anyhow::Result<BTreeMap<String, BundleRegistryRecord>> {
    let Some(registry) = bundle_admin::existing_registry().await? else {
        return Ok(BTreeMap::new());
    };
    Ok(registry
        .snapshot()
        .await?
        .bundles
        .into_iter()
        .map(|record| (record.bundle_id.clone(), record))
        .collect())
}

pub(super) async fn search(
    query: &str,
    registry: Option<&str>,
    installed: bool,
    scope: Option<ScopeFilter>,
    json: bool,
) -> anyhow::Result<()> {
    let mut installed_ids = BTreeSet::new();
    if matches!(scope, None | Some(ScopeFilter::User)) {
        installed_ids.extend(user_records().await?.into_keys());
    }
    if matches!(scope, None | Some(ScopeFilter::Project)) {
        let project = project_dir()?;
        for entry in crate::project_install::try_project_bundles(&project)?
            .into_iter()
            .flatten()
        {
            installed_ids.insert(entry.bundle_id().to_owned());
        }
    }
    let clients = RegistryConfig::load()?.clients(registry)?;
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    for client in clients {
        for entry in client.index().await?.bundles {
            let present = installed_ids.contains(&entry.id);
            let searchable = [&entry.id, &entry.summary]
                .into_iter()
                .chain(&entry.tags)
                .chain(&entry.capabilities);
            if (!installed || present)
                && searchable
                    .into_iter()
                    .any(|value| value.to_lowercase().contains(&query))
            {
                rows.push((entry, present, client.name().to_owned()));
            }
        }
    }
    if json {
        let payload: Vec<serde_json::Value> = rows
            .iter()
            .map(|(entry, present, registry_name)| {
                serde_json::json!({
                    "name": entry.id,
                    "version": entry.latest_version,
                    "runtime": entry.runtime_kind,
                    "trust": entry.trust_tier,
                    "installed": present,
                    "registry": registry_name,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("NAME VERSION RUNTIME TRUST INSTALLED REGISTRY");
        for (entry, present, registry_name) in rows {
            println!(
                "{} {} {} {} {} {}",
                entry.id,
                entry.latest_version,
                entry.runtime_kind,
                entry.trust_tier,
                if present { "yes" } else { "no" },
                registry_name
            );
        }
    }
    Ok(())
}

pub(super) async fn info(id: &str, registry: Option<&str>) -> anyhow::Result<()> {
    let clients = RegistryConfig::load()?.clients(registry)?;
    let (_, manifest) = find_bundle(&clients, id).await?;
    println!("{}", serde_json::to_string_pretty(&manifest)?);
    Ok(())
}

pub(super) struct InstallOptions<'a> {
    pub(super) policy: NamespaceInstallPolicy,
    pub(super) scope: Scope,
    pub(super) require_official: bool,
    pub(super) yes: bool,
    pub(super) db: &'a str,
    pub(super) find_backend: &'a FindBackend,
}

pub(super) async fn install_git(
    git: &str,
    registry: Option<&str>,
    auto_toolchain: bool,
    options: &InstallOptions<'_>,
) -> anyhow::Result<()> {
    let target = ArtifactTarget::current()?;
    let recipe = source_build::git_recipe(git, target.abi_version)?;
    let clients = RegistryConfig::load()?.clients(registry)?;
    let bytes = source_build::build(
        &recipe,
        &clients,
        &build_options(&target, auto_toolchain, options),
    )
    .await?;
    install_source(&bytes, options).await
}

fn build_options<'a>(
    target: &'a ArtifactTarget,
    auto_toolchain: bool,
    options: &InstallOptions<'_>,
) -> BuildOptions<'a> {
    BuildOptions {
        target,
        rustc: hya_runtime_abi::RUSTC_VERSION,
        yes: options.yes,
        auto_toolchain,
        abi_sdk_override: None,
    }
}

async fn install_source(bytes: &[u8], options: &InstallOptions<'_>) -> anyhow::Result<()> {
    let staged = tempfile::tempdir()?;
    let path = staged.path().join("source.hyabundle");
    std::fs::write(&path, bytes)?;
    let public = bundle_admin::inspect_installable(&path)?;
    install_inspected(
        public,
        None,
        options.policy,
        options.scope,
        options.yes,
        options.db,
        options.find_backend,
    )
    .await
}

pub(super) async fn install(
    spec: Option<BundleSpec>,
    profile: Option<&str>,
    registry: Option<&str>,
    (from_source, auto_toolchain): (bool, bool),
    options: &InstallOptions<'_>,
) -> anyhow::Result<()> {
    let mut clients = RegistryConfig::load()?.clients(registry)?;
    let mut require_official = options.require_official;
    let roots = if let Some(profile) = profile {
        let (pos, profile) = find_profile(&clients, profile).await?;
        let origin = clients.remove(pos);
        require_official |= origin.is_official();
        clients.insert(0, origin);
        profile
            .bundles
            .iter()
            .map(|spec| spec.parse())
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        vec![spec.context("expected a bundle ID")?]
    };
    let installed = if options.scope == Scope::User {
        user_records().await?
    } else {
        BTreeMap::new()
    };
    let target = ArtifactTarget::current()?;
    let bundles = resolve_selected(&clients, &roots, &target, from_source)
        .await
        .map_err(|error| {
            if let Some(RegistryError::NoMatchingNativeArtifact {
                bundle_id,
                version,
                has_source_recipe: true,
                ..
            }) = error.downcast_ref()
            {
                let hint =
                    format!("{error}; try hya bundle install {bundle_id}@{version} --from-source");
                return error.context(hint);
            }
            error
        })?;
    let mut inspected = Vec::new();
    for bundle in bundles {
        let strict = bundle_requires_official(
            require_official,
            &bundle.registry,
            installed_trust_tier(&installed, &bundle.manifest.id),
        );
        if bundle.artifact.is_some() {
            let bundle = bundle.into_prebuilt()?;
            if let Some(package) = inspect_resolved(&bundle, &installed, strict).await? {
                inspected.push((package, Some((bundle, strict))));
            }
        } else {
            anyhow::ensure!(
                !strict && bundle.manifest.trust_tier != "official",
                "official artifact {} requires a signed prebuilt archive",
                bundle.manifest.id
            );
            let bytes = bundle
                .build_source(&build_options(&target, auto_toolchain, options))
                .await?;
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("source.hyabundle");
            std::fs::write(&path, bytes)?;
            inspected.push(((bundle_admin::inspect_installable(&path)?, None), None));
        }
    }
    for ((public, provenance), prebuilt) in inspected {
        match prebuilt {
            Some((bundle, strict)) => {
                install_prebuilt(
                    public, provenance, &bundle, &installed, &target, strict, options,
                )
                .await?;
            }
            None => install_package(public, provenance, options).await?,
        }
    }
    Ok(())
}

pub(super) async fn upgrade(
    id: Option<&str>,
    registry: Option<&str>,
    options: &InstallOptions<'_>,
) -> anyhow::Result<()> {
    let installed = user_records().await?;
    if let Some(id) = id {
        anyhow::ensure!(
            installed.contains_key(id),
            "bundle {id} is not installed in the user registry"
        );
    }
    let target = ArtifactTarget::current()?;
    let clients = RegistryConfig::load()?.clients(registry)?;
    let mut roots = Vec::new();
    for record in installed
        .values()
        .filter(|record| id.is_none_or(|id| id == record.bundle_id))
    {
        let (_, manifest) = match find_bundle(&clients, &record.bundle_id).await {
            Err(error)
                if id.is_none()
                    && matches!(error.downcast_ref(), Some(RegistryError::BundleNotFound(_))) =>
            {
                continue;
            }
            result => result?,
        };
        let (version, artifact) = match select(&manifest, None, &target) {
            Err(error)
                if matches!(
                    error.downcast_ref(),
                    Some(RegistryError::NoMatchingNativeArtifact { .. })
                ) =>
            {
                eprintln!("{error}");
                continue;
            }
            result => result?,
        };
        let version: Version = version.version.parse()?;
        if version > record.version.parse()?
            && !hex::encode(record.source_digest).eq_ignore_ascii_case(&artifact.sha256)
        {
            roots.push(BundleSpec {
                id: record.bundle_id.clone(),
                version: Some(version),
            });
        }
    }
    if roots.is_empty() {
        println!("no bundle upgrades available");
        return Ok(());
    }
    let bundles = resolve(&clients, &roots, &target).await?;
    let mut inspected = Vec::new();
    for bundle in bundles {
        let strict = bundle_requires_official(
            options.require_official,
            &bundle.registry,
            installed_trust_tier(&installed, &bundle.manifest.id),
        );
        if let Some((public, provenance)) = inspect_resolved(&bundle, &installed, strict).await? {
            inspected.push((public, provenance, bundle, strict));
        }
    }
    for (public, provenance, bundle, strict) in inspected {
        install_prebuilt(
            public, provenance, &bundle, &installed, &target, strict, options,
        )
        .await?;
    }
    Ok(())
}

fn bundle_requires_official(
    require_official: bool,
    registry: &crate::registry::RegistryClient,
    installed_trust: Option<TrustTier>,
) -> bool {
    require_official || registry.is_official() || installed_trust == Some(TrustTier::Official)
}

fn installed_trust_tier(
    installed: &BTreeMap<String, BundleRegistryRecord>,
    id: &str,
) -> Option<TrustTier> {
    installed.get(id).map(|record| record.trust_tier)
}

async fn inspect_resolved(
    bundle: &ResolvedBundle,
    installed: &BTreeMap<String, BundleRegistryRecord>,
    require_official: bool,
) -> anyhow::Result<
    Option<(
        crate::package::PublicPackageInspection,
        Option<hya_app::bundle_registry::BundleInstallProvenance>,
    )>,
> {
    let id = &bundle.manifest.id;
    let artifact = &bundle.artifact;
    let version = &bundle.version.version;
    if !require_official
        && bundle.manifest.trust_tier != "official"
        && artifact.sigstore_bundle_url.is_none()
        && let Some(existing) = installed.get(id)
        && existing.version == *version
        && hex::encode(existing.source_digest).eq_ignore_ascii_case(&artifact.sha256)
    {
        bundle.registry.check_artifact(id, artifact, false).await?;
        println!("unchanged {id} {version}");
        return Ok(None);
    }
    let archive = bundle
        .registry
        .download(id, &bundle.manifest.trust_tier, artifact, require_official)
        .await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("package.hyabundle");
    std::fs::write(&path, archive.bytes)?;
    let public = bundle_admin::inspect_installable(&path)?;
    bundle.check_bundle_identity(&public.prepared.bundles()[0])?;
    Ok(Some((public, archive.provenance)))
}

async fn install_prebuilt(
    public: crate::package::PublicPackageInspection,
    provenance: Option<hya_app::bundle_registry::BundleInstallProvenance>,
    bundle: &ResolvedBundle,
    installed: &BTreeMap<String, BundleRegistryRecord>,
    target: &ArtifactTarget,
    require_official: bool,
    options: &InstallOptions<'_>,
) -> anyhow::Result<()> {
    let Err(error) = Box::pin(install_package(public, provenance, options)).await else {
        return Ok(());
    };
    if error
        .downcast_ref::<hya_tool_loader::V3LoadError>()
        .is_some_and(|error| error.failure.rejects_host())
        && let Some(fallback) = bundle.fallback_v2(target)?
    {
        eprintln!("{error}; using ABI v2 for the same release");
        if let Some((public, provenance)) =
            inspect_resolved(&fallback, installed, require_official).await?
        {
            Box::pin(install_package(public, provenance, options)).await?;
        }
        return Ok(());
    }
    Err(error)
}

async fn install_package(
    public: crate::package::PublicPackageInspection,
    provenance: Option<hya_app::bundle_registry::BundleInstallProvenance>,
    options: &InstallOptions<'_>,
) -> anyhow::Result<()> {
    install_inspected(
        public,
        provenance.filter(|_| options.scope == Scope::User),
        options.policy,
        options.scope,
        options.yes,
        options.db,
        options.find_backend,
    )
    .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::registry::RegistryClient;

    #[test]
    fn per_bundle_strictness_does_not_force_community_bundle_to_official() {
        let official = RegistryClient::new(RegistryEntry {
            name: "official".into(),
            url: "https://registry.example.com/official".into(),
        })
        .unwrap();
        let community = RegistryClient::new(RegistryEntry {
            name: "community".into(),
            url: "https://registry.example.com/community".into(),
        })
        .unwrap();

        // Mixed closure: official dependency + community root, without --require-official.
        assert!(bundle_requires_official(false, &official, None));
        assert!(!bundle_requires_official(false, &community, None));
        assert!(!bundle_requires_official(
            false,
            &community,
            Some(TrustTier::Local)
        ));
        assert!(!bundle_requires_official(
            false,
            &community,
            Some(TrustTier::Verified)
        ));

        // Explicit --require-official enforces strictness for every bundle in the closure.
        assert!(bundle_requires_official(true, &official, None));
        assert!(bundle_requires_official(true, &community, None));

        // Replacing an installed official bundle always enforces official provenance.
        assert!(bundle_requires_official(
            false,
            &community,
            Some(TrustTier::Official)
        ));
    }
}
