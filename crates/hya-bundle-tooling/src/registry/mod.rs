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
