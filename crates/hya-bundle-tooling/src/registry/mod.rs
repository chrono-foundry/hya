//! Static registry discovery, verification, bundle resolution and offline mirrors.

mod client;
mod config;
mod mirror;
mod resolve;
mod schema;
pub mod source_build;

pub use client::{RegistryClient, VerifiedArchive};
pub use config::{OFFICIAL_REGISTRY_URL, RegistryConfig, RegistryEntry};
pub use mirror::mirror_profile;
pub use resolve::{
    ArtifactTarget, BundleSpec, RegistryError, ResolvedBundle, find_bundle, find_profile, resolve,
    select,
};
pub use schema::*;

fn segment(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !matches!(value, "." | ".."),
        "invalid registry path component {value:?}"
    );
    Ok(())
}

pub(crate) fn qualified_id(id: &str) -> anyhow::Result<(&str, &str)> {
    let (publisher, name) = id
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("expected publisher/name, got {id:?}"))?;
    segment(publisher)?;
    segment(name)?;
    Ok((publisher, name))
}

fn digest(value: &str) -> anyhow::Result<[u8; 32]> {
    let mut result = [0; 32];
    hex::decode_to_slice(value, &mut result)?;
    Ok(result)
}

fn atomic_json(path: &std::path::Path, data: &impl serde::Serialize) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let parent = path.parent().context("missing JSON parent directory")?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(file.as_file_mut(), data)?;
    file.persist(path)?;
    Ok(())
}

pub(crate) use resolve::{SelectedBundle, resolve_selected};

/// Stage a verified replacement for an installed native bundle against the next host ABI.
///
/// Any `requires` prerequisites declared by the selected replacement version (and its
/// resulting archive) are verified against the currently installed user bundles so an ABI
/// update cannot leave dangling or version-mismatched dependencies.
///
/// # Errors
/// No compatible native release exists, a required prerequisite is unsatisfied, or download,
/// source compilation or verification fails.
pub async fn stage_native_replacement(
    clients: &[RegistryClient],
    installed: &hya_app::bundle_registry::BundleRegistryRecord,
    options: &source_build::BuildOptions<'_>,
    from_source: bool,
    path: &std::path::Path,
) -> anyhow::Result<(
    hya_app::bundle_registry::BundleInstallCandidate,
    Option<hya_app::bundle_registry::BundleInstallProvenance>,
)> {
    let installed_versions = if let Some(user_registry) = crate::admin::existing_registry().await? {
        let mut versions = std::collections::BTreeMap::new();
        for record in user_registry.snapshot().await?.bundles {
            if let Ok(parsed) = record.version.parse::<semver::Version>() {
                versions.insert(record.bundle_id, parsed);
            }
        }
        Some(versions)
    } else {
        None
    };
    stage_native_replacement_inner(
        clients,
        installed,
        installed_versions.as_ref(),
        options,
        from_source,
        path,
    )
    .await
}

/// Like [`stage_native_replacement`], checking replacement prerequisites against an
/// already-loaded map of installed user bundle versions.
///
/// # Errors
/// No compatible native release exists, a required prerequisite is unsatisfied, or download,
/// source compilation or verification fails.
pub async fn stage_native_replacement_with_installed(
    clients: &[RegistryClient],
    installed: &hya_app::bundle_registry::BundleRegistryRecord,
    installed_versions: &std::collections::BTreeMap<String, semver::Version>,
    options: &source_build::BuildOptions<'_>,
    from_source: bool,
    path: &std::path::Path,
) -> anyhow::Result<(
    hya_app::bundle_registry::BundleInstallCandidate,
    Option<hya_app::bundle_registry::BundleInstallProvenance>,
)> {
    stage_native_replacement_inner(
        clients,
        installed,
        Some(installed_versions),
        options,
        from_source,
        path,
    )
    .await
}

async fn stage_native_replacement_inner(
    clients: &[RegistryClient],
    installed: &hya_app::bundle_registry::BundleRegistryRecord,
    installed_versions: Option<&std::collections::BTreeMap<String, semver::Version>>,
    options: &source_build::BuildOptions<'_>,
    from_source: bool,
    path: &std::path::Path,
) -> anyhow::Result<(
    hya_app::bundle_registry::BundleInstallCandidate,
    Option<hya_app::bundle_registry::BundleInstallProvenance>,
)> {
    let (registry, manifest) = find_bundle(clients, &installed.bundle_id).await?;
    let (version, artifact) =
        resolve::select_for_install(&manifest, None, options.target, from_source)?;
    anyhow::ensure!(
        version.runtime_kind == "native"
            && manifest.publisher == installed.publisher
            && version.version.parse::<semver::Version>()? >= installed.version.parse()?,
        "no native ABI replacement at or above installed version {} from publisher {}",
        installed.version,
        installed.publisher
    );
    check_replacement_prerequisites(
        &manifest.id,
        &version.version,
        &version.requires,
        installed_versions,
        &installed.prepared_bytes,
    )?;
    let bundle = SelectedBundle {
        registry,
        manifest,
        version,
        artifact,
    };
    let require_official = installed.trust_tier == hya_bundle_trust::TrustTier::Official
        || bundle.registry.is_official()
        || bundle.manifest.trust_tier == "official";
    let (bytes, provenance) = if bundle.artifact.is_some() {
        let resolved = bundle.into_prebuilt()?;
        let archive = resolved
            .registry
            .download(
                &resolved.manifest.id,
                &resolved.manifest.trust_tier,
                &resolved.artifact,
                require_official,
            )
            .await?;
        resolved.check_identity(&archive.bytes)?;
        (archive.bytes, archive.provenance)
    } else {
        anyhow::ensure!(
            !require_official,
            "official artifact {} requires a signed prebuilt archive",
            bundle.manifest.id
        );
        (bundle.build_source(options).await?, None)
    };
    std::fs::write(path, bytes)?;
    let public = crate::admin::inspect_installable(path)?;
    let replacement = &public.prepared.bundles()[0];
    hya_tool_loader::check_bundle_v3_compatibility(replacement)?;
    check_replacement_prerequisites(
        &replacement.identity().id,
        &replacement.identity().version,
        replacement.requires(),
        installed_versions,
        &installed.prepared_bytes,
    )?;
    Ok((crate::admin::install_candidate(&public), provenance))
}

fn check_replacement_prerequisites(
    bundle_id: &str,
    replacement_version: &str,
    requires: &[String],
    installed_versions: Option<&std::collections::BTreeMap<String, semver::Version>>,
    installed_prepared_bytes: &[u8],
) -> anyhow::Result<()> {
    if requires.is_empty() {
        return Ok(());
    }
    let existing_requires: std::collections::BTreeSet<String> =
        if installed_versions.is_none() && !installed_prepared_bytes.is_empty() {
            let digest = hya_bundle::validation::digest_bytes(installed_prepared_bytes);
            hya_bundle::PreparedCatalog::decode(installed_prepared_bytes, &digest)
                .ok()
                .and_then(|catalog| catalog.bundles().first().map(|b| b.requires().to_vec()))
                .unwrap_or_default()
                .into_iter()
                .collect()
        } else {
            std::collections::BTreeSet::new()
        };
    for raw in requires {
        let spec: BundleSpec = raw.parse()?;
        anyhow::ensure!(
            spec.id != bundle_id,
            "replacement {bundle_id}@{replacement_version} cannot require itself"
        );
        if let Some(versions) = installed_versions {
            let Some(actual) = versions.get(&spec.id) else {
                anyhow::bail!(
                    "replacement {bundle_id}@{replacement_version} requires missing prerequisite {}; \
                     install it with `hya bundle install {raw}` before updating",
                    spec.id
                );
            };
            if let Some(required) = &spec.version {
                anyhow::ensure!(
                    actual == required,
                    "replacement {bundle_id}@{replacement_version} requires {}@{required}, \
                     but {} is installed at {actual}",
                    spec.id,
                    spec.id
                );
            }
        } else {
            anyhow::ensure!(
                spec.version.is_none() && existing_requires.contains(&spec.id),
                "replacement {bundle_id}@{replacement_version} introduces prerequisite {raw} \
                 which cannot be verified without an installed bundle snapshot"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::BTreeMap;

    use super::check_replacement_prerequisites;

    #[test]
    fn native_replacement_checks_required_prerequisites_and_pins() {
        let mut installed = BTreeMap::new();
        installed.insert("acme/app".into(), semver::Version::new(1, 0, 0));
        installed.insert("acme/dep".into(), semver::Version::new(1, 0, 0));

        // Satisfied unpinned and matching pinned prerequisites pass.
        check_replacement_prerequisites(
            "acme/app",
            "1.1.0",
            &["acme/dep".into(), "acme/dep@1.0.0".into()],
            Some(&installed),
            &[],
        )
        .unwrap();

        // Missing prerequisite fails clearly.
        let missing = check_replacement_prerequisites(
            "acme/app",
            "1.1.0",
            &["acme/new-dep".into()],
            Some(&installed),
            &[],
        )
        .unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("missing prerequisite acme/new-dep"),
            "{missing}"
        );

        // Mismatched version pin fails clearly.
        let mismatch = check_replacement_prerequisites(
            "acme/app",
            "2.0.0",
            &["acme/dep@2.0.0".into()],
            Some(&installed),
            &[],
        )
        .unwrap_err();
        assert!(
            mismatch.to_string().contains("requires acme/dep@2.0.0")
                && mismatch.to_string().contains("installed at 1.0.0"),
            "{mismatch}"
        );

        // Without an installed snapshot, new prerequisites are rejected fail-closed.
        let unverified = check_replacement_prerequisites(
            "acme/app",
            "1.1.0",
            &["acme/new-dep".into()],
            None,
            &[],
        )
        .unwrap_err();
        assert!(
            unverified
                .to_string()
                .contains("introduces prerequisite acme/new-dep"),
            "{unverified}"
        );
    }
}
