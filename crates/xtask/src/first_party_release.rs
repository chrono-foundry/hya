//! Stage hya's trusted first-party bundles for an installed layout and a release.
//!
//! Every bundle in [`FIRST_PARTY_BUNDLES`] becomes
//! `<package-root>/bundles/hya-<name>.hyabundle`, the path an installed backend
//! loads. With `--assets`, each package is also copied as a standalone release
//! asset: `hya-<name>-<version>-<target>.hyabundle` for native bundles (tool
//! families and internal bundles, the ones with a `native/` crate) and
//! `hya-<name>-<version>.hyabundle` for platform-independent bundles.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use hya_bundle::{FIRST_PARTY_BUNDLES, first_party_source_directory, inspect_public_package};

use crate::package_bundle::{package_directory, package_native_library};

/// Inputs for one staging run.
pub(crate) struct StageOptions {
    /// Release version every bundle identity must carry.
    pub(crate) version: String,
    /// Directory holding the built `libhya_<name>` native bundle libraries.
    pub(crate) library_dir: PathBuf,
    /// Installed layout root; packages go to `<root>/bundles/`.
    pub(crate) package_root: PathBuf,
    /// Target triple for library suffixes and asset names; `None` means the host.
    pub(crate) target: Option<String>,
    /// Directory for standalone release assets, when publishing.
    pub(crate) assets: Option<PathBuf>,
}

/// One staged first-party package.
pub(crate) struct StagedBundle {
    /// Installed-layout package path.
    pub(crate) installed: PathBuf,
    /// Standalone release asset path, when assets were requested.
    pub(crate) asset: Option<PathBuf>,
}

/// Parse `stage-first-party-bundles` arguments and stage every bundle.
pub fn run(args: Vec<String>) -> anyhow::Result<()> {
    let usage = "usage: cargo run -p xtask -- stage-first-party-bundles --library-dir <dir> \
                 --package-root <dir> [--version <semver>] [--target <triple> --assets <dir>]";
    for staged in stage(&parse_options(args, usage)?)? {
        println!("{}", staged.installed.display());
        if let Some(asset) = staged.asset {
            println!("{}", asset.display());
        }
    }
    Ok(())
}

pub(crate) fn parse_options(args: Vec<String>, usage: &str) -> anyhow::Result<StageOptions> {
    let mut version = hya_version::BACKEND_VERSION.to_string();
    let (mut library_dir, mut package_root, mut target, mut assets) = (None, None, None, None);
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{flag} needs a value\n{usage}"))?;
        match flag.as_str() {
            "--version" => version = value,
            "--library-dir" => library_dir = Some(PathBuf::from(value)),
            "--package-root" => package_root = Some(PathBuf::from(value)),
            "--target" => target = Some(value),
            "--assets" => assets = Some(PathBuf::from(value)),
            _ => bail!("unknown option {flag}\n{usage}"),
        }
    }
    ensure!(
        assets.is_none() || target.is_some(),
        "--assets requires --target so native asset names carry the platform\n{usage}"
    );
    let library_dir = library_dir.with_context(|| usage.to_owned())?;
    let package_root = package_root.with_context(|| usage.to_owned())?;
    Ok(StageOptions {
        version,
        library_dir,
        package_root,
        target,
        assets,
    })
}

/// Package every first-party bundle and verify its identity and version.
///
/// # Errors
/// Fails when a source or built library is missing, packaging fails, or a
/// package does not carry exactly its identity at `options.version`.
pub(crate) fn stage(options: &StageOptions) -> anyhow::Result<Vec<StagedBundle>> {
    let bundles = options.package_root.join("bundles");
    std::fs::create_dir_all(&bundles).with_context(|| format!("create {}", bundles.display()))?;
    if let Some(assets) = &options.assets {
        std::fs::create_dir_all(assets).with_context(|| format!("create {}", assets.display()))?;
    }
    let suffix = library_suffix(options.target.as_deref());
    let mut staged = Vec::with_capacity(FIRST_PARTY_BUNDLES.len());
    for identity in FIRST_PARTY_BUNDLES {
        let name = identity
            .strip_prefix("hya/")
            .with_context(|| format!("first-party identity {identity} lacks hya/"))?;
        let source = first_party_source_directory(identity)
            .with_context(|| format!("missing in-tree source for {identity}"))?;
        let installed = bundles.join(format!("hya-{name}.hyabundle"));
        let native = source.join("native").is_dir();
        if native {
            let stem = format!("hya_{}", name.replace('-', "_"));
            let library = options.library_dir.join(format!("lib{stem}{suffix}"));
            ensure!(
                library.is_file(),
                "{identity} needs its built library at {}",
                library.display()
            );
            package_native_library(&source, &library, &installed)?;
        } else {
            package_directory(&source, &installed)?;
        }
        verify_package(&installed, identity, &options.version)?;
        let asset = match (&options.assets, &options.target) {
            (Some(assets), Some(target)) => {
                let file = if native {
                    format!("hya-{name}-{}-{target}.hyabundle", options.version)
                } else {
                    format!("hya-{name}-{}.hyabundle", options.version)
                };
                let asset = assets.join(file);
                std::fs::copy(&installed, &asset).with_context(|| {
                    format!("copy {} to {}", installed.display(), asset.display())
                })?;
                Some(asset)
            }
            _ => None,
        };
        staged.push(StagedBundle { installed, asset });
    }
    Ok(staged)
}

/// Require one package to hold exactly `identity` at `version`.
fn verify_package(package: &Path, identity: &str, version: &str) -> anyhow::Result<()> {
    let bytes = std::fs::read(package).with_context(|| format!("read {}", package.display()))?;
    let catalog = inspect_public_package(&bytes)
        .with_context(|| format!("verify staged package {}", package.display()))?;
    let [bundle] = catalog.bundles() else {
        bail!("{} must contain exactly one bundle", package.display());
    };
    ensure!(
        bundle.identity().id == identity,
        "{} contains {} instead of {identity}",
        package.display(),
        bundle.identity().id
    );
    ensure!(
        bundle.identity().version == version,
        "{identity} is version {} but the release is {version}; update its bundle.yaml",
        bundle.identity().version
    );
    Ok(())
}

/// Derive the canonical ordered list of first-party native bundle crate names
/// from [`FIRST_PARTY_BUNDLES`] and each bundle's `native/Cargo.toml`.
pub(crate) fn first_party_native_bundle_crates(root: &Path) -> anyhow::Result<Vec<String>> {
    let mut crates = Vec::new();
    for identity in FIRST_PARTY_BUNDLES {
        let name = identity
            .strip_prefix("hya/")
            .with_context(|| format!("first-party identity {identity} lacks hya/"))?;
        let manifest = root
            .join("bundles/builtin")
            .join(name)
            .join("native/Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&manifest)
            .with_context(|| format!("read {}", manifest.display()))?;
        let value: toml::Value =
            toml::from_str(&text).with_context(|| format!("parse {}", manifest.display()))?;
        let pkg_name = value
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .with_context(|| format!("{} missing [package].name", manifest.display()))?;
        crates.push(pkg_name.to_owned());
    }
    Ok(crates)
}

/// Dynamic library suffix for `target`, or for the host when `None`.
fn library_suffix(target: Option<&str>) -> &'static str {
    match target {
        None => std::env::consts::DLL_SUFFIX,
        Some(target) if target.contains("apple") => ".dylib",
        Some(target) if target.contains("windows") => ".dll",
        Some(_) => ".so",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::collections::BTreeSet;
    use std::path::Path;

    use super::first_party_native_bundle_crates;

    fn extract_dash_p_packages(line: &str) -> BTreeSet<String> {
        let mut pkgs = BTreeSet::new();
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for pair in tokens.windows(2) {
            if pair[0] == "-p" {
                pkgs.insert(pair[1].to_owned());
            }
        }
        pkgs
    }

    #[test]
    fn canonical_native_bundle_crate_inventory_matches_cargo_alias_and_workflows() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let canonical: BTreeSet<String> = first_party_native_bundle_crates(&root)
            .expect("derive canonical native bundle crates")
            .into_iter()
            .collect();
        assert!(
            !canonical.is_empty(),
            "expected at least one first-party native bundle crate"
        );

        // 1. `.cargo/config.toml` `build-hya` alias must match canonical set + `hya-backend`.
        let cargo_cfg: toml::Value = toml::from_str(
            &std::fs::read_to_string(root.join(".cargo/config.toml"))
                .expect("read .cargo/config.toml"),
        )
        .expect("parse .cargo/config.toml");
        let build_hya = cargo_cfg["alias"]["build-hya"]
            .as_str()
            .expect("alias.build-hya");
        let mut alias_crates = extract_dash_p_packages(build_hya);
        assert!(
            alias_crates.remove("hya-backend"),
            "build-hya must include -p hya-backend"
        );
        assert_eq!(
            alias_crates, canonical,
            ".cargo/config.toml build-hya drifted from canonical FIRST_PARTY_BUNDLES native crates"
        );

        // 2. `.github/workflows/release.yml` `--lib` cargo builds must match canonical set.
        let release_yml = std::fs::read_to_string(root.join(".github/workflows/release.yml"))
            .expect("read release.yml");
        let mut release_crates = BTreeSet::new();
        for line in release_yml.lines() {
            if line.contains("cargo build") && line.contains("--lib") {
                release_crates.extend(extract_dash_p_packages(line));
            }
        }
        assert_eq!(
            release_crates, canonical,
            ".github/workflows/release.yml native --lib crate list drifted from canonical inventory"
        );

        // 3. `.github/workflows/ci.yml` `for stem in hya_hashline ...` loops must match canonical stems
        //    (ignoring documented example bundle stems).
        let canonical_stems: BTreeSet<String> = canonical
            .iter()
            .map(|name| name.replace('-', "_"))
            .collect();
        let ci_yml =
            std::fs::read_to_string(root.join(".github/workflows/ci.yml")).expect("read ci.yml");
        let mut checked_loops = 0usize;
        for line in ci_yml.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("for stem in ")
                && rest.contains("hya_hashline")
            {
                let items = rest.split(';').next().unwrap_or(rest);
                let mut stems: BTreeSet<String> =
                    items.split_whitespace().map(str::to_owned).collect();
                stems.remove("hya_cli_driver_example");
                stems.remove("hya_mini_agents_example");
                assert_eq!(
                    stems, canonical_stems,
                    ".github/workflows/ci.yml native stem loop drifted from canonical inventory: {trimmed}"
                );
                checked_loops += 1;
            }
        }
        assert!(
            checked_loops >= 2,
            "expected at least 2 native bundle stem loops in .github/workflows/ci.yml"
        );
    }
}
