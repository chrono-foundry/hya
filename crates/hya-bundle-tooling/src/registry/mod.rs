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
/// # Errors
/// No compatible native release exists, or download, source compilation or verification fails.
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
    Ok((crate::admin::install_candidate(&public), provenance))
}
