//! Compile a pinned native bundle against the released ABI SDK.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Cursor, IsTerminal as _},
    path::{Component, Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context as _, ensure};
use hya_app::bundle_registry::load_bundle_trusted_root;
use hya_bundle::BundleSource;
use hya_bundle_trust::{OfficialPolicy, verify_artifact_bundle};
use reqwest::Url;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::{ArtifactTarget, RegistryClient, RegistrySourceRecipe, client::hya_cache_dir, digest};

const V3: u32 = hya_tool_loader::ABI_VERSION_V3;
const V3_CRATES: &[&str] = &["hya-bundle-sdk", "hya-native-v3-wire"];
const CRATES: [&str; 4] = ["hya-proto", "hya-provider", "hya-runtime-abi", "hya-tool"];

/// User consent and SDK selection for one native build.
pub struct BuildOptions<'a> {
    /// Expected host target and ABI.
    pub target: &'a ArtifactTarget,
    /// Exact host compiler identity.
    pub rustc: &'a str,
    /// Run without prompting.
    pub yes: bool,
    /// Install and select the pinned Rust toolchain.
    pub auto_toolchain: bool,
    /// Use this extracted SDK ahead of the environment and cache.
    pub abi_sdk_override: Option<PathBuf>,
}

/// Parse a direct Git source specification.
///
/// # Errors
/// The URL, ref, or optional subdirectory is malformed.
pub fn git_recipe(spec: &str) -> anyhow::Result<RegistrySourceRecipe> {
    let mut url = Url::parse(
        spec.strip_prefix("git:")
            .context("expected git:<url>#<ref>")?,
    )?;
    let reference = url
        .fragment()
        .filter(|value| !value.is_empty())
        .context("Git source requires #<ref>")?
        .to_owned();
    let mut query = url.query_pairs();
    let subdir = match query.next() {
        Some((key, value)) if key == "subdir" && !value.is_empty() && query.next().is_none() => {
            Some(value.into_owned())
        }
        None => None,
        _ => anyhow::bail!("Git source accepts only ?subdir=<path>"),
    };
    url.set_fragment(None);
    url.set_query(None);
    Ok(RegistrySourceRecipe {
        git_url: url.into(),
        commit: reference,
        subdir,
        crate_dir: String::new(),
        abi_version: 0, // Direct Git builds derive the ABI from bundle.yaml.
        compatible_abi_sdk: None,
        native_v3: Default::default(),
    })
}

/// Build a native package from a Git source and verify its exported ABI.
///
/// # Errors
/// Consent, SDK acquisition, toolchain or ABI verification, Git, build, or packaging fails.
pub async fn build(
    recipe: &RegistrySourceRecipe,
    registries: &[RegistryClient],
    options: &BuildOptions<'_>,
) -> anyhow::Result<Vec<u8>> {
    let target = options.target;
    check_source_abi(recipe.abi_version, &recipe.native_v3, target)?;
    let expected_digest = digest(&target.abi_digest)?;
    super::segment(&target.target)?;
    let url = Url::parse(&recipe.git_url)?;
    super::config::validate_url(&url)?;
    ensure!(
        matches!(url.scheme(), "https" | "file"),
        "Git source must use https:// or file://"
    );
    ensure!(
        !recipe.commit.is_empty()
            && !recipe.commit.starts_with('-')
            && !recipe.commit.contains(':'),
        "invalid Git ref"
    );

    let checkout = tempfile::tempdir()?;
    let root = checkout.path().join("source");
    fs::create_dir(&root)?;
    let root = root.canonicalize()?;
    let git = |args: &[&str]| {
        checked(
            Command::new("git")
                .current_dir(&root)
                .env("GIT_DIR", checkout.path().join("git"))
                .env("GIT_WORK_TREE", &root)
                .args(args),
            "git",
        )
    };
    git(&["init", "--quiet"])?;
    git(&[
        "fetch",
        "--quiet",
        "--depth=1",
        "--no-tags",
        "--",
        &recipe.git_url,
        &recipe.commit,
    ])?;
    let commit = String::from_utf8(git(&["rev-parse", "FETCH_HEAD^{commit}"])?.stdout)?;
    if matches!(recipe.commit.len(), 40 | 64)
        && recipe.commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        ensure!(
            commit.trim().eq_ignore_ascii_case(&recipe.commit),
            "fetched Git commit does not match the pinned recipe"
        );
    }
    git(&[
        "-c",
        "core.hooksPath=/dev/null",
        "checkout",
        "--quiet",
        "--detach",
        "FETCH_HEAD",
    ])?;
    let bundle = if let Some(subdir) = &recipe.subdir {
        inside(&root, subdir)?
    } else {
        root.clone()
    };
    let doc: Manifest = serde_norway::from_slice(&fs::read(inside(&bundle, "bundle.yaml")?)?)?;
    let runtime = doc.runtime;
    let major = runtime.abi_version;
    ensure!(
        runtime.kind == "native" && major != 0,
        "expected native ABI in bundle.yaml"
    );
    ensure!(
        recipe.abi_version == 0 || recipe.abi_version == major,
        "bundle.yaml ABI does not match source recipe"
    );
    check_source_abi(major, &runtime.native_v3, target)?;
    if recipe.abi_version == V3 {
        ensure!(
            recipe.native_v3 == runtime.native_v3,
            "bundle.yaml interfaces and encoding differ from the source recipe"
        );
    }
    let crates: &[&str] = if major == V3 { V3_CRATES } else { &CRATES };
    let sdk_source = SdkSource::resolve(recipe, registries, options, major).await?;
    let summary = build_summary(recipe, commit.trim(), options, &sdk_source.origin());
    if options.yes {
        eprint!("{summary}");
    } else {
        ensure!(
            std::io::stdin().is_terminal(),
            "{summary}source builds require -y with non-interactive stdin"
        );
        crate::cli::install::confirm(&summary, "build", false)?;
    }

    let cache = hya_cache_dir()?;
    let toolchain = options
        .rustc
        .split_whitespace()
        .nth(1)
        .context("missing Rust toolchain version")?;
    if options.auto_toolchain
        && !Command::new("rustup")
            .args(["which", "--toolchain", toolchain, "rustc"])
            .output()
            .context("locate pinned Rust toolchain")?
            .status
            .success()
    {
        checked(
            Command::new("rustup").args([
                "toolchain",
                "install",
                toolchain,
                "--profile",
                "minimal",
            ]),
            "install pinned Rust toolchain",
        )?;
    }
    let tool = |name: &str| {
        if options.auto_toolchain {
            let mut cmd = Command::new("rustup");
            cmd.args(["run", toolchain, name]);
            cmd
        } else {
            Command::new(name)
        }
    };
    let actual = tool("rustc").arg("-V").output().context("run rustc -V")?;
    let actual_version = String::from_utf8_lossy(&actual.stdout);
    ensure!(
        actual.status.success() && actual_version.trim() == options.rustc,
        "expected {}, got {}; run rustup toolchain install {toolchain} and select it, or pass --auto-toolchain",
        options.rustc,
        actual_version.trim()
    );

    let sdk = sdk_source
        .acquire(options, &cache, checkout.path(), major)
        .await?;
    let sdk_lock = fs::read(sdk.join("Cargo.lock.abi"))?;
    let sdk = if fs::read(sdk.join("Cargo.lock")).ok().as_ref() == Some(&sdk_lock) {
        sdk
    } else {
        let copy = checkout.path().join("sdk-copy");
        checked(
            Command::new("cp").arg("-R").arg(&sdk).arg(&copy),
            "copy SDK into the build directory",
        )?;
        fs::write(copy.join("Cargo.lock"), &sdk_lock)?;
        copy.canonicalize()?
    };

    let crate_dir = if recipe.crate_dir.is_empty() {
        runtime.crate_dir.as_deref().unwrap_or(".")
    } else {
        &recipe.crate_dir
    };
    let manifest = inside(&bundle, &format!("{crate_dir}/Cargo.toml"))?;
    let source = BundleSource::read_directory(&bundle)?;
    let build_cache = std::env::var_os("HYA_NATIVE_BUILD_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| cache.join("native-build-target").join(&target.abi_digest));
    fs::create_dir_all(&build_cache)?;
    let build_cache = build_cache.canonicalize()?;
    let build_lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(build_cache.join(".hya-source-build.lock"))?;
    build_lock
        .try_lock()
        .context("another build is using this native build cache")?;
    let sysroot = checked(
        tool("rustc").args(["--print", "sysroot"]),
        "locate pinned Rust compiler",
    )?;
    let compiler = Path::new(String::from_utf8(sysroot.stdout)?.trim()).join("bin/rustc");
    let mut patches = Vec::new();
    for name in crates {
        let path = sdk.join("crates").join(name);
        let value = toml::Value::String(path.to_str().context("SDK path must be UTF-8")?.into());
        patches.extend([
            "--config".into(),
            format!("patch.crates-io.{name}.path={value}"),
        ]);
    }
    let cargo = || {
        let mut command = tool("cargo");
        command
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", &build_cache)
            .env("RUSTC", &compiler)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .args(&patches);
        command
    };

    let locate = checked(
        cargo()
            .args([
                "locate-project",
                "--workspace",
                "--message-format",
                "plain",
                "--manifest-path",
            ])
            .arg(&manifest),
        "locate bundle Cargo workspace",
    )?;
    let workspace = PathBuf::from(String::from_utf8(locate.stdout)?.trim()).canonicalize()?;
    ensure!(
        workspace.starts_with(&root),
        "bundle Cargo workspace is outside the Git checkout"
    );
    let lock = workspace.with_file_name("Cargo.lock");
    fs::write(&lock, &sdk_lock)?;
    checked(
        cargo()
            .args(["metadata", "--format-version", "1", "--filter-platform"])
            .arg(&target.target)
            .arg("--manifest-path")
            .arg(&manifest),
        "resolve source dependencies",
    )?;
    if major != V3 {
        check_lock(&sdk_lock, &fs::read(&lock)?)?;
    }

    let tree = |command: &mut Command, manifest: &Path| {
        checked(
            command
                .env("CARGO_TERM_COLOR", "never")
                .args([
                    "tree", "--color", "never", "--locked", "--edges", "normal", "--prefix",
                    "none", "--format", "{p}|{f}", "--target",
                ])
                .arg(&target.target)
                .arg("--manifest-path")
                .arg(manifest),
            "check native ABI dependency features",
        )
    };
    let source_tree = tree(&mut cargo(), &manifest)?;
    let source_tree_text = std::str::from_utf8(&source_tree.stdout)?;
    for name in crates {
        let sdk_crate = sdk.join("crates").join(name);
        ensure!(
            source_tree_text.lines().any(|line| {
                line.starts_with(&format!("{name} v"))
                    && line.contains(&format!(" ({})|", sdk_crate.display()))
            }),
            "source build must use SDK crate {name}; declare it as a crates.io dependency or path to the ABI SDK"
        );
    }
    if major != V3 {
        let sdk_tree = tree(
            tool("cargo")
                .current_dir(&sdk)
                .env("RUSTC", &compiler)
                .env("CARGO_NET_OFFLINE", "true"),
            &sdk.join("Cargo.toml"),
        )?;
        let sdk_dependencies = abi_features(&sdk_tree.stdout);
        let source_dependencies = abi_features(&source_tree.stdout);
        ensure!(
            sdk_dependencies == source_dependencies,
            "source build changes native ABI dependency versions or features: expected {sdk_dependencies:?}, got {source_dependencies:?}"
        );
    }

    let mut child = cargo()
        .args(["build", "--locked", "--release", "--target"])
        .arg(&target.target)
        .args([
            "--message-format=json-render-diagnostics",
            "--manifest-path",
        ])
        .arg(&manifest)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("start Cargo build")?;
    use std::io::BufRead as _;
    let stdout = child.stdout.take().context("read Cargo build output")?;
    let mut libraries = BTreeSet::new();
    let outputs = (|| -> anyhow::Result<()> {
        for line in std::io::BufReader::new(stdout).lines() {
            let line = line?;
            let message: serde_json::Value = match serde_json::from_str(&line) {
                Ok(message) => message,
                Err(_) => {
                    eprintln!("{line}");
                    continue;
                }
            };
            if let Some(rendered) = message["message"]["rendered"].as_str() {
                eprint!("{rendered}");
            }
            if message["reason"] == "compiler-artifact"
                && message["manifest_path"]
                    .as_str()
                    .is_some_and(|path| Path::new(path) == manifest)
                && message["target"]["crate_types"]
                    .as_array()
                    .is_some_and(|types| types.iter().any(|item| item == "cdylib"))
                && let Some(files) = message["filenames"].as_array()
            {
                libraries.extend(
                    files
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(PathBuf::from)
                        .filter(|file| {
                            matches!(
                                file.extension().and_then(|ext| ext.to_str()),
                                Some("so" | "dylib")
                            )
                        }),
                );
            }
        }
        Ok(())
    })();
    let status = child.wait()?;
    outputs?;
    ensure!(status.success(), "native Cargo build failed ({status})");
    ensure!(
        libraries.len() == 1,
        "expected one cdylib from {}",
        manifest.display()
    );
    let library = libraries
        .first()
        .context("Cargo did not produce a cdylib")?;
    if major != V3 {
        check_library(library, expected_digest)?;
    }
    let source = source.with_file(runtime.library, fs::read(library)?);
    Ok(crate::package::write_public_package_for_abi(
        &source,
        &target.target,
        major,
        &target.abi_digest,
        options.rustc,
    )?)
}

#[derive(Deserialize)]
struct Manifest {
    runtime: Runtime,
}

#[derive(Deserialize)]
struct Runtime {
    kind: String,
    abi_version: u32,
    library: String,
    crate_dir: Option<String>,
    #[serde(default, flatten)]
    native_v3: hya_bundle::NativeV3Metadata,
}

pub(super) fn check_source_abi(
    major: u32,
    metadata: &hya_bundle::NativeV3Metadata,
    target: &ArtifactTarget,
) -> anyhow::Result<()> {
    if major == V3 {
        ensure!(
            target.allow_v3,
            "host does not support ABI v3 source builds"
        );
        metadata.validate().map_err(anyhow::Error::msg)?;
        metadata.check_host(hya_tool_loader::ABI_V3_REVISIONS)?;
    } else {
        ensure!(
            major == 0 || major == target.abi_version,
            "source recipe requires ABI version {major}"
        );
        ensure!(metadata.is_empty(), "interface metadata requires ABI v3");
    }
    Ok(())
}

fn inside(root: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let relative = Path::new(relative);
    ensure!(
        relative
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "source path must be relative to the checkout: {}",
        relative.display()
    );
    let path = root.join(relative).canonicalize()?;
    ensure!(
        path.starts_with(root),
        "source path leaves the checkout: {}",
        path.display()
    );
    Ok(path)
}

fn checked(command: &mut Command, what: &str) -> anyhow::Result<Output> {
    let output = command.output().with_context(|| format!("run {what}"))?;
    ensure!(
        output.status.success(),
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

fn abi_features(tree: &[u8]) -> BTreeMap<String, BTreeSet<String>> {
    // These are the dependency feature sets included by hya-runtime-abi/build.rs.
    const ABI_DEPS: [&str; 5] = ["indexmap", "serde_json", "tokio", "tokio-util", "uuid"];
    let mut result = BTreeMap::<String, BTreeSet<String>>::new();
    for line in String::from_utf8_lossy(tree).lines() {
        if let Some((package, features)) = line.split_once('|')
            && let Some((name, version)) = package.split_once(" v")
            && ABI_DEPS.contains(&name)
        {
            result
                .entry(name.to_owned())
                .or_default()
                .insert(format!("{version}:{}", features.trim_end_matches(" (*)")));
        }
    }
    result
}

fn check_lock(seed: &[u8], resolved: &[u8]) -> anyhow::Result<()> {
    #[derive(Deserialize)]
    struct Lock {
        package: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: String,
        source: Option<String>,
        checksum: Option<String>,
        #[serde(default)]
        dependencies: Vec<String>,
    }
    let seed: Lock = toml::from_str(std::str::from_utf8(seed)?)?;
    let resolved: Lock = toml::from_str(std::str::from_utf8(resolved)?)?;
    for package in &resolved.package {
        ensure!(
            package.name != "tokio"
                || !package
                    .dependencies
                    .iter()
                    .any(|dep| dep.split_whitespace().next() == Some("parking_lot")),
            "native ABI forbids tokio/parking_lot"
        );
    }
    for package in &resolved.package {
        let mut locked = seed
            .package
            .iter()
            .filter(|dep| dep.name == package.name)
            .peekable();
        if locked.peek().is_some() {
            ensure!(
                locked.any(|dep| dep.version == package.version
                    && dep.source == package.source
                    && dep.checksum == package.checksum),
                "source build lockfile diverges from Cargo.lock.abi at {} {}",
                package.name,
                package.version
            );
        }
    }
    Ok(())
}

fn validate_sdk(path: &Path, options: &BuildOptions<'_>, major: u32) -> anyhow::Result<()> {
    let info: serde_json::Value =
        serde_json::from_slice(&fs::read(path.join("abi-manifest.json"))?)?;
    ensure!(
        info["target"] == options.target.target
            && if major == V3 {
                info["abi_major"] == V3
            } else {
                info["abi_digest"] == options.target.abi_digest
                    && info["abi_version"] == options.target.abi_version
                    && info["rustc"] == options.rustc
            },
        "SDK manifest at {} does not match the host ABI",
        path.display()
    );
    Ok(())
}

fn build_summary(
    recipe: &RegistrySourceRecipe,
    commit: &str,
    options: &BuildOptions<'_>,
    sdk_origin: &str,
) -> String {
    format!(
        "Build {}@{commit} for {} (Cargo may execute build scripts).\n  Required rustc -V: {}\n  ABI SDK: {sdk_origin}\n",
        recipe.git_url, options.target.target, options.rustc
    )
}

enum SdkSource<'a> {
    Directory(PathBuf),
    Archive(PathBuf),
    Registry {
        registry: &'a RegistryClient,
        url: Url,
        archive_sha: Option<[u8; 32]>,
        lock_sha: Option<[u8; 32]>,
    },
}

impl<'a> SdkSource<'a> {
    async fn resolve(
        recipe: &RegistrySourceRecipe,
        registries: &'a [RegistryClient],
        options: &BuildOptions<'_>,
        major: u32,
    ) -> anyhow::Result<Self> {
        if let Some(path) = options
            .abi_sdk_override
            .clone()
            .or_else(|| std::env::var_os("HYA_ABI_SDK_DIR").map(PathBuf::from))
        {
            return Ok(Self::Directory(path.canonicalize()?));
        }
        if let Some(archive) = std::env::var_os("HYA_ABI_SDK_ARCHIVE") {
            let path = if let Some(url) = archive
                .to_str()
                .filter(|value| value.starts_with("file://"))
            {
                Url::parse(url)?
                    .to_file_path()
                    .map_err(|()| anyhow::anyhow!("invalid SDK file URL"))?
            } else {
                PathBuf::from(archive)
            };
            return Ok(Self::Archive(path.canonicalize()?));
        }
        for registry in registries {
            let snapshot = if major == V3 {
                None
            } else {
                registry.abi_snapshot(&options.target.abi_digest).await?
            };
            if let Some(url) = snapshot
                .as_ref()
                .and_then(|item| item.abi_sdk_url.as_deref())
                .or(recipe.compatible_abi_sdk.as_deref())
            {
                return Ok(Self::Registry {
                    registry,
                    url: registry.url(url)?,
                    archive_sha: snapshot
                        .as_ref()
                        .and_then(|item| item.abi_sdk_sha256.as_deref())
                        .map(digest)
                        .transpose()?,
                    lock_sha: snapshot
                        .as_ref()
                        .and_then(|item| item.cargo_lock_sha256.as_deref())
                        .map(digest)
                        .transpose()?,
                });
            }
        }
        anyhow::bail!(
            "no ABI SDK published for this host; set HYA_ABI_SDK_DIR or HYA_ABI_SDK_ARCHIVE"
        )
    }

    fn origin(&self) -> String {
        match self {
            Self::Directory(path) | Self::Archive(path) => path.display().to_string(),
            Self::Registry { url, .. } => url.to_string(),
        }
    }

    async fn acquire(
        self,
        options: &BuildOptions<'_>,
        cache: &Path,
        checkout: &Path,
        major: u32,
    ) -> anyhow::Result<PathBuf> {
        let sdk = checkout.join("sdk");
        match self {
            Self::Directory(path) => {
                validate_sdk(&path, options, major)?;
                return Ok(path);
            }
            Self::Archive(path) => {
                fs::create_dir(&sdk)?;
                extract_sdk(&fs::read(path)?, &sdk)?;
                validate_sdk(&sdk, options, major)?;
            }
            Self::Registry {
                registry,
                url,
                archive_sha,
                lock_sha,
            } => {
                let parent = sdk_cache_dir(cache, &options.target.abi_digest, registry, &url);
                fs::create_dir_all(&parent)?;
                let cached = parent.join("archive.tar.gz");
                let (bytes, downloaded) = match fs::read(&cached) {
                    Ok(bytes) => (bytes, false),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                        registry
                            .bytes(&url, 128 * 1024 * 1024)
                            .await?
                            .with_context(|| format!("ABI SDK missing at {url}"))?,
                        true,
                    ),
                    Err(error) => {
                        return Err(error).with_context(|| format!("read {}", cached.display()));
                    }
                };
                verify_registry_sdk(
                    registry,
                    &url,
                    &bytes,
                    archive_sha,
                    |proof_url| async move { registry.bytes(&proof_url, 8 * 1024 * 1024).await },
                )
                .await?;
                fs::create_dir(&sdk)?;
                extract_sdk(&bytes, &sdk)?;
                validate_sdk(&sdk, options, major)?;
                check_sdk_digest(&fs::read(sdk.join("Cargo.lock.abi"))?, lock_sha, "lockfile")?;
                if downloaded {
                    use std::io::Write as _;
                    let mut file = tempfile::NamedTempFile::new_in(&parent)?;
                    file.write_all(&bytes)?;
                    file.persist(&cached)?;
                }
            }
        }
        fs::copy(sdk.join("Cargo.lock.abi"), sdk.join("Cargo.lock"))?;
        Ok(sdk.canonicalize()?)
    }
}

fn sdk_cache_dir(cache: &Path, abi: &str, registry: &RegistryClient, url: &Url) -> PathBuf {
    let origin = format!("{}\n{}\n{url}", registry.name(), registry.root());
    let origin_sha = hex::encode(Sha256::digest(origin));
    cache.join("abi-sdk").join(abi).join(&origin_sha[..32])
}

fn check_sdk_digest(
    bytes: &[u8],
    expected: Option<[u8; 32]>,
    name: &str,
) -> anyhow::Result<[u8; 32]> {
    let actual = Sha256::digest(bytes).into();
    ensure!(
        expected.is_none_or(|expected| actual == expected),
        "ABI SDK {name} checksum mismatch"
    );
    Ok(actual)
}

const MAX_SDK_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SDK_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SDK_ENTRIES: usize = 10_000;

async fn verify_registry_sdk<F, Fut>(
    registry: &RegistryClient,
    url: &Url,
    bytes: &[u8],
    archive_sha: Option<[u8; 32]>,
    fetch_proof: F,
) -> anyhow::Result<[u8; 32]>
where
    F: FnOnce(Url) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<Vec<u8>>>>,
{
    let sha = check_sdk_digest(bytes, archive_sha, "archive")?;
    if registry.is_official() && registry.is_https() {
        let proof_url = super::client::sigstore_sidecar(url);
        let proof = fetch_proof(proof_url.clone()).await?.with_context(|| {
            format!("official ABI SDK requires a Sigstore signature at {proof_url}")
        })?;
        verify_artifact_bundle(
            sha,
            std::str::from_utf8(&proof)?,
            &load_bundle_trusted_root()?,
            &OfficialPolicy::new(
                ["https://github.com/chrono-foundry/hya"],
                "https://github.com/chrono-foundry/hya/.github/workflows/release.yml",
            ),
        )?;
    }
    Ok(sha)
}

struct BoundedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: std::io::Read> std::io::Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            return Err(std::io::Error::other(
                "decompressed ABI SDK exceeds size limit",
            ));
        }
        Ok(n)
    }
}

fn extract_sdk(bytes: &[u8], to: &Path) -> anyhow::Result<()> {
    extract_sdk_with_limits(
        bytes,
        to,
        MAX_SDK_DECOMPRESSED_BYTES,
        MAX_SDK_EXTRACTED_BYTES,
        MAX_SDK_ENTRIES,
    )
}

fn extract_sdk_with_limits(
    bytes: &[u8],
    to: &Path,
    max_decompressed_bytes: u64,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> anyhow::Result<()> {
    let reader = BoundedReader {
        inner: flate2::read::GzDecoder::new(Cursor::new(bytes)),
        read: 0,
        limit: max_decompressed_bytes,
    };
    let mut archive = tar::Archive::new(reader);
    let mut size = 0u64;
    let mut entries = 0usize;
    for entry in archive.entries()? {
        let mut entry = entry?;
        entries = entries.saturating_add(1);
        ensure!(
            entries <= max_entries,
            "ABI SDK archive exceeds maximum entry count ({max_entries})"
        );
        ensure!(
            entry
                .path()?
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "invalid ABI SDK archive path"
        );
        let kind = entry.header().entry_type();
        ensure!(
            kind.is_file() || kind.is_dir(),
            "unexpected ABI SDK archive entry type"
        );
        size = size.saturating_add(entry.size());
        ensure!(
            size <= max_extracted_bytes,
            "extracted ABI SDK exceeds size limit"
        );
        ensure!(
            entry.unpack_in(to)?,
            "ABI SDK archive entry leaves extraction directory"
        );
    }
    Ok(())
}

#[cfg(unix)]
fn check_library(path: &Path, expected: [u8; 32]) -> anyhow::Result<()> {
    use std::ffi::{CStr, CString};
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    // The user has already consented to native code execution for this source.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        let error = unsafe { CStr::from_ptr(libc::dlerror()) };
        anyhow::bail!("load built native bundle: {}", error.to_string_lossy());
    }
    let symbol = unsafe { libc::dlsym(handle, hya_runtime_abi::SYMBOL_ABI_V2.as_ptr().cast()) };
    let mut actual = [0; 32];
    if !symbol.is_null() {
        // The native bundle contract defines this symbol's C signature.
        let abi: hya_runtime_abi::AbiDigestFn = unsafe { std::mem::transmute(symbol) };
        unsafe { abi(actual.as_mut_ptr()) };
    }
    unsafe { libc::dlclose(handle) };
    ensure!(
        !symbol.is_null(),
        "built library does not export hya_native_abi_v2"
    );
    ensure!(
        actual == expected,
        "built library ABI {} does not match host ABI {}",
        hex::encode(actual),
        hex::encode(expected)
    );
    Ok(())
}

#[cfg(not(unix))]
fn check_library(_path: &Path, _expected: [u8; 32]) -> anyhow::Result<()> {
    anyhow::bail!("native source builds require a Unix host")
}

impl super::SelectedBundle {
    pub(crate) async fn build_source(&self, options: &BuildOptions<'_>) -> anyhow::Result<Vec<u8>> {
        let recipe = self
            .version
            .source
            .as_ref()
            .context("missing registry source recipe")?;
        ensure!(
            matches!(recipe.commit.len(), 40 | 64)
                && recipe.commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "registry source recipe must pin a full Git commit"
        );
        ensure!(
            recipe.abi_version != 0
                && (recipe.abi_version != V3 || self.manifest.schema_version == 2),
            "ABI v3 source recipes require Registry v2"
        );
        let bytes = build(recipe, std::slice::from_ref(&self.registry), options).await?;
        let catalog = hya_bundle::inspect_public_package(&bytes)?;
        let [bundle] = catalog.bundles() else {
            anyhow::bail!("expected one native bundle");
        };
        let identity = bundle.identity();
        ensure!(
            identity.id == self.manifest.id
                && identity.publisher == self.manifest.publisher
                && identity.version == self.version.version,
            "source identity does not match {}@{}",
            self.manifest.id,
            self.version.version
        );
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::registry::RegistryEntry;

    #[test]
    fn sdk_origin_is_shown_and_partitions_the_cache() {
        let registry = |name: &str, url: &str| {
            RegistryClient::new(RegistryEntry {
                name: name.into(),
                url: url.into(),
            })
            .unwrap()
        };
        let official = registry("official", "https://example.org/official");
        let community = registry("community", "https://example.org/community");
        let url = Url::parse("https://example.org/abi-sdk.tar.gz").unwrap();
        let target = ArtifactTarget::current().unwrap();
        let cache = Path::new("cache");
        assert_ne!(
            sdk_cache_dir(cache, &target.abi_digest, &official, &url),
            sdk_cache_dir(cache, &target.abi_digest, &community, &url)
        );
        let recipe = git_recipe("git:https://example.org/source.git#main").unwrap();
        let options = BuildOptions {
            target: &target,
            rustc: "rustc 1.99.0",
            yes: false,
            auto_toolchain: false,
            abi_sdk_override: None,
        };
        let prompt = build_summary(&recipe, "exact-commit", &options, url.as_str());
        for text in [url.as_str(), "source.git@exact-commit", options.rustc] {
            assert!(prompt.contains(text), "{prompt}");
        }
    }

    #[test]
    fn sdk_checksums_reject_wrong_bytes() {
        for name in ["archive", "lockfile"] {
            let expected = Sha256::digest(b"published").into();
            assert!(check_sdk_digest(b"published", Some(expected), name).is_ok());
            let error = check_sdk_digest(b"different", Some(expected), name).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("ABI SDK {name} checksum mismatch"))
            );
        }
    }

    #[tokio::test]
    async fn official_https_sdk_requires_sigstore_even_with_unsigned_checksum() {
        let official = RegistryClient::new(RegistryEntry {
            name: "official".into(),
            url: "https://example.org/official".into(),
        })
        .unwrap();
        let community = RegistryClient::new(RegistryEntry {
            name: "community".into(),
            url: "https://example.org/community".into(),
        })
        .unwrap();
        let url = Url::parse("https://example.org/hya-abi-sdk-test.tar.gz").unwrap();
        let bytes = b"sdk-archive-bytes";
        let sha: [u8; 32] = Sha256::digest(bytes).into();

        let requested = std::sync::Arc::new(std::sync::Mutex::new(None::<Url>));
        let requested_clone = std::sync::Arc::clone(&requested);
        let err = verify_registry_sdk(&official, &url, bytes, Some(sha), move |proof_url| {
            *requested_clone.lock().unwrap() = Some(proof_url);
            async { Ok(None) }
        })
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("official ABI SDK requires a Sigstore signature"),
            "{err}"
        );
        assert_eq!(
            requested.lock().unwrap().as_ref().map(Url::as_str),
            Some("https://example.org/hya-abi-sdk-test.tar.gz.sigstore.json")
        );

        let verified = verify_registry_sdk(&community, &url, bytes, Some(sha), |_| async {
            panic!("community registry should not fetch official Sigstore proof")
        })
        .await
        .unwrap();
        assert_eq!(verified, sha);
    }

    #[test]
    fn extract_sdk_rejects_excessive_entries_and_decompressed_size() {
        fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
            let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, *name, Cursor::new(*data))
                    .unwrap();
            }
            let encoder = builder.into_inner().unwrap();
            encoder.finish().unwrap()
        }

        let valid = build_tar_gz(&[("ok.txt", b"hello")]);
        let ok_dir = tempfile::tempdir().unwrap();
        extract_sdk(&valid, ok_dir.path()).unwrap();
        assert_eq!(fs::read(ok_dir.path().join("ok.txt")).unwrap(), b"hello");

        let too_many_dir = tempfile::tempdir().unwrap();
        let entry_names: Vec<String> = (0..=MAX_SDK_ENTRIES).map(|i| format!("f{i}.txt")).collect();
        let many_refs: Vec<(&str, &[u8])> = entry_names
            .iter()
            .map(|name| (name.as_str(), b"".as_slice()))
            .collect();
        let many_archive = build_tar_gz(&many_refs);
        let err = extract_sdk(&many_archive, too_many_dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("maximum entry count"),
            "expected entry cap rejection, got: {err}"
        );

        let large_payload = vec![0u8; 8192];
        let large_archive = build_tar_gz(&[("big.bin", &large_payload)]);
        let decomp_dir = tempfile::tempdir().unwrap();
        let err = extract_sdk_with_limits(&large_archive, decomp_dir.path(), 4096, 65536, 100)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("decompressed ABI SDK exceeds size limit"),
            "expected decompressed cap rejection, got: {err:#}"
        );

        let extracted_dir = tempfile::tempdir().unwrap();
        let err = extract_sdk_with_limits(&large_archive, extracted_dir.path(), 65536, 4096, 100)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("extracted ABI SDK exceeds size limit"),
            "expected extracted cap rejection, got: {err}"
        );
    }
}
