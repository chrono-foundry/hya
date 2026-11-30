use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use anyhow::Context as _;
use futures::future::BoxFuture;
use semver::{Version, VersionReq};

use super::{
    RegistryArtifact, RegistryBundleManifest, RegistryBundleVersion, RegistryClient,
    RegistryProfile, digest, qualified_id,
};

/// A qualified bundle identifier with an optional exact SemVer pin.
#[derive(Clone, Debug)]
pub struct BundleSpec {
    /// Qualified publisher/name identifier.
    pub id: String,
    /// Exact version when pinned.
    pub version: Option<Version>,
}

impl FromStr for BundleSpec {
    type Err = anyhow::Error;

    fn from_str(spec: &str) -> anyhow::Result<Self> {
        let (id, version) = match spec.split_once('@') {
            Some((id, version)) => (id, Some(version.parse()?)),
            None => (spec, None),
        };
        qualified_id(id)?;
        Ok(Self {
            id: id.into(),
            version,
        })
    }
}

/// Native build identity to resolve for, including for a future host.
#[derive(Clone, Debug)]
pub struct ArtifactTarget {
    /// Rust target triple.
    pub target: String,
    /// Native ABI version.
    pub abi_version: u32,
    /// ABI SHA-256 in hexadecimal.
    pub abi_digest: String,
    /// Hya host release used to evaluate version requirements.
    pub hya_version: Version,
}

impl ArtifactTarget {
    /// Build the selection criteria for the running Hya executable.
    ///
    /// # Errors
    /// The compiled release version is invalid.
    pub fn current() -> anyhow::Result<Self> {
        Ok(Self {
            target: hya_runtime_abi::TARGET_TRIPLE.into(),
            abi_version: hya_runtime_abi::ABI_VERSION_V2,
            abi_digest: hya_runtime_abi::abi_digest_v2_hex(),
            hya_version: hya_version::VERSION.parse()?,
        })
    }
}

/// Structured failures that callers can use to offer a source build.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// No bundle manifest exists in the selected registries.
    #[error("bundle {0} was not found in the selected registries")]
    BundleNotFound(String),
    /// No native archive was built for this exact host ABI.
    #[error(
        "no native artifact for {bundle_id}@{version} on {target} with ABI {abi_digest} (source recipe: {has_source_recipe})"
    )]
    NoMatchingNativeArtifact {
        /// Requested bundle ID.
        bundle_id: String,
        /// Selected release version.
        version: String,
        /// Requested Rust target.
        target: String,
        /// Requested ABI digest.
        abi_digest: String,
        /// Whether this version publishes a source recipe.
        has_source_recipe: bool,
    },
}

/// One release selected for installation, together with its exact archive.
#[derive(Clone, Debug)]
pub struct ResolvedBundle {
    /// Registry supplying the release, archive and advisories.
    pub registry: RegistryClient,
    /// Bundle manifest supplying the publisher and trust claim.
    pub manifest: RegistryBundleManifest,
    /// Selected release and its dependency and source-build metadata.
    pub version: RegistryBundleVersion,
    /// Exact portable or target-specific archive.
    pub artifact: RegistryArtifact,
}

pub(crate) struct SelectedBundle {
    pub registry: RegistryClient,
    pub manifest: RegistryBundleManifest,
    pub version: RegistryBundleVersion,
    pub artifact: Option<RegistryArtifact>,
}

impl SelectedBundle {
    pub(crate) fn into_prebuilt(self) -> anyhow::Result<ResolvedBundle> {
        Ok(ResolvedBundle {
            registry: self.registry,
            manifest: self.manifest,
            version: self.version,
            artifact: self
                .artifact
                .context("expected a resolved prebuilt artifact")?,
        })
    }
}

impl ResolvedBundle {
    /// Check the prepared archive identity against the resolved release.
    ///
    /// # Errors
    /// The package is invalid or its identity disagrees with the manifest.
    pub fn check_identity(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let (catalog, files) = hya_bundle::read_public_package(bytes)?;
        let [bundle] = catalog.bundles() else {
            anyhow::bail!("public package must contain exactly one bundle");
        };
        crate::package::validate_packaged_native(bundle, &files)?;
        self.check_bundle_identity(bundle)
    }

    pub(crate) fn check_bundle_identity(&self, bundle: &hya_bundle::Bundle) -> anyhow::Result<()> {
        let identity = bundle.identity();
        anyhow::ensure!(
            identity.id == self.manifest.id
                && identity.publisher == self.manifest.publisher
                && identity.version == self.version.version,
            "archive identity does not match {}@{}",
            self.manifest.id,
            self.version.version
        );
        for required in bundle.requires() {
            anyhow::ensure!(
                self.version.requires.iter().any(|spec| {
                    spec.split_once('@').map_or(spec.as_str(), |(id, _)| id) == required
                }),
                "registry release for {} omits archive prerequisite {required}",
                identity.id
            );
        }
        let native = bundle
            .runtime()
            .filter(|runtime| runtime.kind == hya_bundle::PreparedRuntimeKind::Native);
        if self.version.runtime_kind == "native" {
            let native = native
                .and_then(|runtime| runtime.native_artifact.as_ref())
                .with_context(|| format!("archive {} has no native build metadata", identity.id))?;
            anyhow::ensure!(
                native.target == self.artifact.target
                    && Some(native.abi_version) == self.artifact.abi_version
                    && self
                        .artifact
                        .abi_digest
                        .as_deref()
                        .is_some_and(|digest| native.abi_digest.eq_ignore_ascii_case(digest)),
                "archive native build identity does not match the registry artifact for {}",
                identity.id
            );
        } else {
            anyhow::ensure!(
                native.is_none(),
                "native archive {} is listed as portable",
                identity.id
            );
        }
        Ok(())
    }
}

/// Find the first manifest in registry priority order.
///
/// # Errors
/// A registry request fails or no registry carries the ID.
pub async fn find_bundle(
    clients: &[RegistryClient],
    id: &str,
) -> anyhow::Result<(RegistryClient, RegistryBundleManifest)> {
    for client in clients {
        if let Some(manifest) = client.bundle(id).await? {
            return Ok((client.clone(), manifest));
        }
    }
    Err(RegistryError::BundleNotFound(id.into()).into())
}

/// Find the first profile and its registry position.
///
/// # Errors
/// A registry request fails or no registry carries the profile.
pub async fn find_profile(
    clients: &[RegistryClient],
    name: &str,
) -> anyhow::Result<(usize, RegistryProfile)> {
    for (pos, client) in clients.iter().enumerate() {
        if let Some(profile) = client.profile(name).await? {
            return Ok((pos, profile));
        }
    }
    anyhow::bail!("profile {name:?} was not found in the selected registries")
}

/// Select a version and archive from a manifest without fetching its dependencies.
///
/// # Errors
/// No compatible release or archive exists, or the metadata is invalid.
pub fn select(
    manifest: &RegistryBundleManifest,
    pin: Option<&Version>,
    target: &ArtifactTarget,
) -> anyhow::Result<(RegistryBundleVersion, RegistryArtifact)> {
    let expected_digest = digest(&target.abi_digest)?;
    let mut compatible = BTreeMap::new();
    for release in &manifest.versions {
        let version: Version = release.version.parse()?;
        let requirement = release
            .hya_version_req
            .as_deref()
            .map(VersionReq::parse)
            .transpose()?;
        if pin.is_none_or(|pin| *pin == version)
            && requirement.is_none_or(|req| req.matches(&target.hya_version))
        {
            anyhow::ensure!(
                compatible.insert(version, release).is_none(),
                "duplicate release {}@{}",
                manifest.id,
                release.version
            );
        }
    }
    let newest = compatible
        .last_key_value()
        .with_context(|| format!("no compatible release of {}", manifest.id))?
        .1;
    for release in compatible.values().rev() {
        let mut matching = Vec::new();
        for artifact in &release.artifacts {
            let selected = match release.runtime_kind.as_str() {
                "native" => {
                    artifact.target == target.target
                        && artifact.abi_version == Some(target.abi_version)
                        && artifact.abi_digest.as_deref().map(digest).transpose()?
                            == Some(expected_digest)
                }
                "static" | "js" | "process" | "tui" | "bun" => artifact.target == "any",
                kind => anyhow::bail!("unsupported runtime kind {kind:?} in {}", manifest.id),
            };
            if selected {
                matching.push(artifact);
            }
        }
        anyhow::ensure!(
            matching.len() <= 1,
            "duplicate matching artifacts for {}@{}",
            manifest.id,
            release.version
        );
        if let Some(artifact) = matching.first() {
            return Ok(((*release).clone(), (*artifact).clone()));
        }
    }
    if newest.runtime_kind == "native" {
        return Err(RegistryError::NoMatchingNativeArtifact {
            bundle_id: manifest.id.clone(),
            version: newest.version.clone(),
            target: target.target.clone(),
            abi_digest: target.abi_digest.clone(),
            has_source_recipe: newest.source.is_some(),
        }
        .into());
    }
    anyhow::bail!(
        "no portable artifact for {}@{}",
        manifest.id,
        newest.version
    )
}

pub(super) fn select_for_install(
    manifest: &RegistryBundleManifest,
    pin: Option<&Version>,
    target: &ArtifactTarget,
    from_source: bool,
) -> anyhow::Result<(RegistryBundleVersion, Option<RegistryArtifact>)> {
    match select(manifest, pin, target) {
        Ok((version, artifact)) => Ok((version, Some(artifact))),
        Err(error) => {
            if from_source
                && let Some(RegistryError::NoMatchingNativeArtifact {
                    version,
                    has_source_recipe: true,
                    ..
                }) = error.downcast_ref()
                && let Some(release) = manifest
                    .versions
                    .iter()
                    .find(|release| &release.version == version)
            {
                return Ok((release.clone(), None));
            }
            Err(error)
        }
    }
}

/// Resolve specs and their transitive requirements, with dependencies first.
///
/// Registry priority follows input order. Exact pins on roots and dependencies
/// must agree and cycles are rejected.
///
/// # Errors
/// A manifest is unavailable, inconsistent or has no compatible artifact.
pub async fn resolve(
    clients: &[RegistryClient],
    roots: &[BundleSpec],
    target: &ArtifactTarget,
) -> anyhow::Result<Vec<ResolvedBundle>> {
    resolve_selected(clients, roots, target, false)
        .await?
        .into_iter()
        .map(SelectedBundle::into_prebuilt)
        .collect()
}

pub(crate) async fn resolve_selected(
    clients: &[RegistryClient],
    roots: &[BundleSpec],
    target: &ArtifactTarget,
    from_source: bool,
) -> anyhow::Result<Vec<SelectedBundle>> {
    let mut root_pins = BTreeMap::new();
    for root in roots {
        pin(&mut root_pins, root)?;
    }
    let mut resolver = Resolver {
        clients,
        target,
        from_source,
        pins: root_pins.clone(),
        observed_pins: BTreeMap::new(),
        manifests: BTreeMap::new(),
        nodes: BTreeMap::new(),
        result: Vec::new(),
    };
    let mut attempts = BTreeSet::new();
    loop {
        anyhow::ensure!(
            attempts.insert(resolver.pins.clone()),
            "registry dependency pins do not converge"
        );
        resolver.nodes.clear();
        resolver.result.clear();
        resolver.observed_pins.clone_from(&root_pins);
        let attempt = async {
            for root in roots {
                resolver.visit(&root.id).await?;
            }
            anyhow::Ok(())
        }
        .await;
        if resolver.pins == resolver.observed_pins {
            attempt?;
            return Ok(resolver.result);
        }
        std::mem::swap(&mut resolver.pins, &mut resolver.observed_pins);
    }
}

struct Resolver<'a> {
    clients: &'a [RegistryClient],
    target: &'a ArtifactTarget,
    from_source: bool,
    pins: BTreeMap<String, Version>,
    observed_pins: BTreeMap<String, Version>,
    manifests: BTreeMap<String, (RegistryClient, RegistryBundleManifest)>,
    nodes: BTreeMap<String, bool>,
    result: Vec<SelectedBundle>,
}

fn pin(pins: &mut BTreeMap<String, Version>, spec: &BundleSpec) -> anyhow::Result<()> {
    if let Some(version) = &spec.version {
        let pin = pins
            .entry(spec.id.clone())
            .or_insert_with(|| version.clone());
        anyhow::ensure!(
            pin == version,
            "conflicting version pins for {}: {pin} and {version}",
            spec.id
        );
    }
    Ok(())
}

impl Resolver<'_> {
    fn visit<'a>(&'a mut self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(state) = self.nodes.get(id) {
                anyhow::ensure!(*state, "cyclic registry dependency at {id}");
                return Ok(());
            }
            self.nodes.insert(id.into(), false);
            let (registry, manifest) = match self.manifests.entry(id.into()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(find_bundle(self.clients, id).await?)
                }
            };
            let (version, artifact) = select_for_install(
                manifest,
                self.observed_pins.get(id).or_else(|| self.pins.get(id)),
                self.target,
                self.from_source,
            )?;
            let dependencies = version
                .requires
                .iter()
                .map(|spec| spec.parse())
                .collect::<anyhow::Result<Vec<_>>>()?;
            for dependency in &dependencies {
                pin(&mut self.observed_pins, dependency)?;
            }
            let registry = registry.clone();
            let manifest = manifest.clone();
            for dependency in dependencies {
                self.visit(&dependency.id).await?;
            }
            self.nodes.insert(id.into(), true);
            self.result.push(SelectedBundle {
                registry,
                manifest,
                version,
                artifact,
            });
            Ok(())
        })
    }
}
