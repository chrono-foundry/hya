use std::{collections::BTreeMap, path::Path};

use anyhow::Context as _;
use hya_bundle_trust::AdvisoryList;

use super::{
    ArtifactTarget, RegistryClient, atomic_json,
    client::default_discovery,
    resolve::{find_profile, resolve},
};

/// Export one registry's verified profile closure as an offline static registry.
///
/// The destination must be absent or an empty directory. All output is staged
/// before publishing it. Signed advisory bytes and signatures are preserved.
///
/// # Errors
/// Profile resolution, verification, or publication fails.
pub async fn mirror_profile(
    clients: &[RegistryClient],
    profile_name: &str,
    target: &ArtifactTarget,
    out: &Path,
) -> anyhow::Result<()> {
    let (pos, mut profile) = find_profile(clients, profile_name).await?;
    let client = &clients[pos];
    let roots = profile
        .bundles
        .iter()
        .map(|spec| spec.parse())
        .collect::<anyhow::Result<Vec<_>>>()?;
    let resolved = resolve(std::slice::from_ref(client), &roots, target).await?;
    let mut index = client.index().await?;

    let parent = out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let staged = tempfile::tempdir_in(parent)?;
    let root = staged.path();
    std::fs::create_dir_all(root.join("v1/artifacts"))?;

    let mut versions = BTreeMap::new();
    for mut bundle in resolved {
        let id = &bundle.manifest.id;
        let downloaded = client
            .download(id, &bundle.manifest.trust_tier, &bundle.artifact)
            .await?;
        bundle.check_identity(&downloaded.bytes)?;
        let artifact_path = format!(
            "v1/artifacts/{}.hyabundle",
            hex::encode(super::digest(&bundle.artifact.sha256)?)
        );
        std::fs::write(root.join(&artifact_path), downloaded.bytes)?;
        bundle.artifact.filename = artifact_path.trim_start_matches("v1/artifacts/").into();
        bundle.artifact.download_url = artifact_path.clone();
        bundle.artifact.sigstore_bundle_url = if let Some(signature) = downloaded.sigstore {
            let path = format!("{artifact_path}.sigstore.json");
            std::fs::write(root.join(&path), signature)?;
            Some(path)
        } else {
            None
        };
        versions.insert(
            id.clone(),
            (
                bundle.version.version.clone(),
                bundle.artifact.target.clone(),
            ),
        );
        bundle.version.artifacts = vec![bundle.artifact];
        bundle.manifest.versions = vec![bundle.version];
        atomic_json(
            &root.join(format!("v1/bundles/{id}.json")),
            &bundle.manifest,
        )?;
    }

    for (spec, requested) in profile.bundles.iter_mut().zip(roots) {
        *spec = format!("{}@{}", requested.id, versions[&requested.id].0);
    }
    index.profiles = vec![profile.name.clone()];
    index.bundles.retain_mut(|entry| {
        let Some((version, target)) = versions.get(&entry.id) else {
            return false;
        };
        entry.latest_version.clone_from(version);
        entry.supported_targets = vec![target.clone()];
        true
    });
    atomic_json(&root.join("v1/index.json"), &index)?;
    atomic_json(
        &root.join(format!("v1/profiles/{}.json", profile.name)),
        &profile,
    )?;

    let mut discovery = default_discovery("mirror".into());
    discovery.abi_url_template = None;
    let advisories_path = "v1/advisories.json";
    discovery.advisories_url = Some(advisories_path.into());
    if let Some(advisories) = client.advisories().await? {
        std::fs::write(root.join(advisories_path), &advisories.bytes)?;
        if let Some(signature) = &advisories.signature {
            std::fs::write(
                root.join(format!("{advisories_path}.sigstore.json")),
                signature,
            )?;
        }
    } else {
        atomic_json(
            &root.join(advisories_path),
            &AdvisoryList {
                schema_version: 1,
                generated_at: index.generated_at,
                advisories: Vec::new(),
            },
        )?;
    }
    atomic_json(&root.join(".well-known/hya-registry.json"), &discovery)?;
    std::fs::rename(root, out).with_context(|| format!("publish mirror to {}", out.display()))?;
    Ok(())
}
