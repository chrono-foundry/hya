use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use clap::Parser;
use hya_bundle::{BundleSource, SourceFile};
use hya_bundle_trust::TrustTier;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    cli::{BundleCommand, run},
    registry::{ArtifactTarget, RegistryError},
};

use super::sigstore_fixture::{signed_advisories, signed_fixture};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    bundle: BundleCommand,
}

async fn cli(args: &[&str]) -> anyhow::Result<()> {
    run(
        Cli::try_parse_from(std::iter::once("bundle").chain(args.iter().copied()))?.bundle,
        "remote-test.db".into(),
        &|_| Box::pin(async { None }),
    )
    .await
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn write_json(path: &Path, json: &Value) {
    write(path, serde_json::to_vec(json).unwrap());
}

fn release(root: &Path, name: &str, version: &str, requires: &[&str], native: bool) -> Value {
    let mut manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, publisher: acme, version: {version} }}\n"
    );
    if !requires.is_empty() {
        let ids: Vec<_> = requires
            .iter()
            .map(|spec| spec.split_once('@').map_or(*spec, |(id, _)| id))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        manifest.push_str(&format!("requires: {}\n", json!(ids)));
    }
    let mut files = Vec::new();
    let runtime = if native {
        manifest.push_str("runtime: { kind: native, abi_version: 2, library: libfixture.so }\n");
        files.push(SourceFile::new(
            "libfixture.so",
            crate::package::native_library_fixture(hya_runtime_abi::TARGET_TRIPLE),
        ));
        "native"
    } else {
        "static"
    };
    files.push(SourceFile::new("bundle.yaml", manifest.into_bytes()));
    let bytes = crate::write_public_package(&BundleSource::new(name, files)).unwrap();
    let filename = format!("{name}-{version}.hyabundle");
    let path = format!("v1/artifacts/{filename}");
    write(&root.join(&path), &bytes);
    let mut artifact = json!({
        "target": "any", "filename": filename, "download_url": path,
        "sha256": hex::encode(Sha256::digest(&bytes)), "size_bytes": bytes.len()
    });
    if native {
        let target = ArtifactTarget::current().unwrap();
        artifact["target"] = json!(target.target);
        artifact["abi_version"] = json!(target.abi_version);
        artifact["abi_digest"] = json!(target.abi_digest);
    }
    json!({
        "version": version, "published_at": "2026-01-01T00:00:00Z", "requires": requires,
        "runtime_kind": runtime, "artifacts": [artifact]
    })
}

fn bundle(root: &Path, name: &str, versions: &[Value], tier: &str) {
    write_json(
        &root.join(format!("v1/bundles/acme/{name}.json")),
        &json!({
            "schema_version": 1, "id": format!("acme/{name}"), "publisher": "acme",
            "versions": versions, "trust_tier": tier,
        }),
    );
}

fn index_entry(name: &str, version: &str) -> Value {
    json!({
        "id": format!("acme/{name}"), "publisher": "acme", "name": name, "summary": "",
        "runtime_kind": "static", "has_tui": false, "trust_tier": "local", "capabilities": [],
        "latest_version": version, "tags": [], "supported_targets": ["any"],
        "supports_source_build": false,
    })
}

async fn records() -> Vec<hya_app::bundle_registry::BundleRegistryRecord> {
    crate::admin::existing_registry()
        .await
        .unwrap()
        .unwrap()
        .snapshot()
        .await
        .unwrap()
        .bundles
}

async fn serve_file(
    root: PathBuf,
    conditional: Arc<AtomicUsize>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path().trim_start_matches('/');
    let index = path == "v1/index.json";
    if index
        && headers
            .get(header::IF_NONE_MATCH)
            .is_some_and(|etag| etag == "\"fixture\"")
    {
        conditional.fetch_add(1, Ordering::Relaxed);
        return StatusCode::NOT_MODIFIED.into_response();
    }
    match fs::read(root.join(path)) {
        Ok(bytes) if index => ([(header::ETAG, "\"fixture\"")], bytes).into_response(),
        Ok(bytes) => bytes.into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(unix)]
async fn check_native_fallback(root: &Path, target: &ArtifactTarget) {
    let v3 = crate::write_public_package(&BundleSource::new("v3-demo", vec![
        SourceFile::new(
            "bundle.yaml",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: libfixture.so, encoding: protobuf, required_interfaces: [{ interface_id: 1, min_revision: 2 }] }\n",
        ),
        SourceFile::new("libfixture.so", crate::package::native_library_fixture(&target.target)),
    ])).unwrap();
    let path = "v2/artifacts/v3-demo-abi3.hyabundle";
    // Deliberately leave the v3 artifact absent: its requirements must reject it
    // during resolution, even when no compatible fallback exists.
    let mut dual = release(root, "v3-demo", "1.0.0", &[], true);
    let fallback_sha = dual["artifacts"][0]["sha256"].as_str().unwrap().to_owned();
    dual["artifacts"].as_array_mut().unwrap().push(json!({
        "target": target.target, "abi_major": 3, "filename": "v3-demo-abi3.hyabundle",
        "download_url": path, "sha256": hex::encode(Sha256::digest(&v3)), "size_bytes": v3.len(),
        "encoding": "protobuf", "required_interfaces": [{ "interface_id": 1, "min_revision": 2 }],
        "future_artifact_field": true
    }));
    dual["artifacts"][0]["abi_digest"] = json!("0".repeat(64));
    let discovery_path = root.join(".well-known/hya-registry-v2.json");
    let discovery = json!({
        "protocol_version": 2, "name": "test", "index_url": "v2/index.json",
        "bundle_url_template": "v2/bundles/{publisher}/{name}.json",
        "profile_url_template": "v2/profiles/{name}.json",
        "future_discovery_field": true,
    });
    write_json(&discovery_path, &discovery);
    let publish = |version: &serde_json::Value| {
        let manifest = json!({
            "schema_version": 2, "id": "acme/v3-demo", "publisher": "acme",
            "trust_tier": "local", "versions": [version], "future_manifest_field": true
        });
        write(
            &root.join("v2/bundles/acme/v3-demo.json"),
            serde_json::to_vec(&manifest).unwrap(),
        );
    };
    publish(&dual);
    let rejected = cli(&["install", "acme/v3-demo", "-y"]).await.unwrap_err();
    assert!(
        rejected.to_string().contains("SessionStore revision 2"),
        "{rejected}"
    );
    assert!(
        !records()
            .await
            .iter()
            .any(|row| row.bundle_id == "acme/v3-demo")
    );
    dual["artifacts"][0]["abi_digest"] = json!(target.abi_digest);
    publish(&dual);
    cli(&["install", "acme/v3-demo", "-y"]).await.unwrap();
    let installed = records()
        .await
        .into_iter()
        .find(|row| row.bundle_id == "acme/v3-demo")
        .unwrap();
    assert_eq!(installed.version, "1.0.0");
    assert_eq!(hex::encode(installed.source_digest), fallback_sha);
    let compatible = crate::write_public_package(&BundleSource::new("v3-demo", vec![
        SourceFile::new(
            "bundle.yaml",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: libfixture.so, encoding: protobuf, required_interfaces: [{ interface_id: 1, min_revision: 1 }] }\n",
        ),
        SourceFile::new("libfixture.so", crate::package::native_library_fixture(&target.target)),
    ])).unwrap();
    let sha = hex::encode(Sha256::digest(&compatible));
    write(&root.join(path), &compatible);
    dual["artifacts"][1]["sha256"] = json!(sha);
    dual["artifacts"][1]["size_bytes"] = json!(compatible.len());
    dual["artifacts"][1]["required_interfaces"][0]["min_revision"] = json!(1);
    publish(&dual);
    cli(&["upgrade", "acme/v3-demo", "-y"]).await.unwrap();
    assert!(
        records()
            .await
            .iter()
            .any(|row| row.bundle_id == "acme/v3-demo" && hex::encode(row.source_digest) == sha)
    );
    write_json(
        &root.join("v2/index.json"),
        &json!({
            "schema_version": 2, "generated_at": "", "profiles": ["native"],
            "bundles": [index_entry("v3-demo", "1.0.0")], "future_index_field": true
        }),
    );
    write_json(
        &root.join("v2/profiles/native.json"),
        &json!({
            "schema_version": 2, "name": "native", "version": "1.0.0",
            "description": "test v3 profile", "bundles": ["acme/v3-demo"], "future_profile_field": true
        }),
    );
    let dir = tempfile::tempdir().unwrap();
    let mirror = dir.path().join("mirror");
    cli(&[
        "mirror",
        "--profile",
        "native",
        "--target",
        &target.target,
        "--out",
        mirror.to_str().unwrap(),
    ])
    .await
    .unwrap();
    assert!(mirror.join(".well-known/hya-registry-v2.json").is_file());
    let mirror_url = reqwest::Url::from_directory_path(&mirror).unwrap();
    let client = crate::registry::RegistryClient::new(crate::registry::RegistryEntry {
        name: "mirror".into(),
        url: mirror_url.into(),
    })
    .unwrap();
    let manifest = client.bundle("acme/v3-demo").await.unwrap().unwrap();
    assert_eq!(manifest.versions[0].artifacts[0].abi_major, Some(3));
    assert_eq!(manifest.versions[0].artifacts[0].sha256, sha);
    std::fs::remove_file(discovery_path).unwrap();
}

#[tokio::test]
async fn remote_registry_cli_lifecycle() {
    const CHILD: &str = "HYA_TEST_REMOTE_REGISTRY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::install::tests::remote::remote_registry_cli_lifecycle",
                "--nocapture",
            ])
            .current_dir(temp.path())
            .env(CHILD, "1")
            .env("RUST_MIN_STACK", "8388608")
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env_remove("HYA_HOME")
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .env("HYA_SIGSTORE_TRUSTED_ROOT", temp.path().join("root.json"))
            .env_remove("HYA_REGISTRY_URL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains("acme/top 1.0.0 static local yes test"),
            "{stdout}"
        );
        assert!(stdout.contains("trust_tier=official"), "{stdout}");
        let installed: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with("installed acme/"))
            .take(3)
            .collect();
        assert!(installed[0].starts_with("installed acme/leaf"), "{stdout}");
        assert!(
            installed[1].starts_with("installed acme/middle"),
            "{stdout}"
        );
        assert!(installed[2].starts_with("installed acme/top"), "{stdout}");
        return;
    }

    let cwd = std::env::current_dir().unwrap();
    let root = cwd.join("registry");
    let leaf = release(&root, "leaf", "1.0.0", &[], false);
    let middle = release(&root, "middle", "1.0.0", &["acme/leaf"], false);
    let top = release(
        &root,
        "top",
        "1.0.0",
        &["acme/middle", "acme/leaf@1.0.0"],
        false,
    );
    bundle(&root, "leaf", std::slice::from_ref(&leaf), "local");
    bundle(&root, "middle", &[middle], "local");
    bundle(&root, "top", &[top], "local");
    write_json(
        &root.join("v1/index.json"),
        &json!({
            "schema_version": 1, "generated_at": "", "profiles": ["default"],
            "bundles": (["leaf", "middle", "top"].map(|name| index_entry(name, "1.0.0")))
        }),
    );
    write_json(
        &root.join("v1/profiles/default.json"),
        &json!({
            "schema_version": 1, "name": "default", "version": "1.0.0",
            "description": "test profile", "bundles": ["acme/top", "acme/leaf"]
        }),
    );

    let conditional = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback({
        let root = root.clone();
        let conditional = conditional.clone();
        move |uri, headers| serve_file(root.clone(), conditional.clone(), uri, headers)
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    assert!(
        cli(&["registry", "add", "bad", "http://example.com"])
            .await
            .is_err()
    );
    cli(&["search", "--remote", "--registry", &url, ""])
        .await
        .unwrap();
    assert!(
        cli(&["search", "--remote", "--registry", "http://example.com", ""])
            .await
            .unwrap_err()
            .to_string()
            .contains("registry URL must use HTTPS")
    );
    cli(&["install", "--profile", "default", "--registry", &url, "-y"])
        .await
        .unwrap();
    cli(&["registry", "remove", "official"]).await.unwrap();
    cli(&["registry", "add", "test", &url]).await.unwrap();
    cli(&["registry", "list", "--json"]).await.unwrap();
    cli(&["registry", "refresh", "test"]).await.unwrap();
    cli(&["search", "", "--remote"]).await.unwrap();
    assert_eq!(conditional.load(Ordering::Relaxed), 1);
    cli(&["info", "acme/top", "--registry", "test"])
        .await
        .unwrap();
    cli(&["search", "top", "--remote", "--installed"])
        .await
        .unwrap();
    assert_eq!(records().await.len(), 3);

    let standalone = release(&root, "standalone", "1.0.0", &[], false);
    let standalone_next = release(&root, "standalone", "2.0.0", &[], false);
    bundle(
        &root,
        "standalone",
        &[standalone.clone(), standalone_next],
        "local",
    );
    cli(&["install", "acme/standalone@1.0.0", "-y"])
        .await
        .unwrap();
    cli(&["upgrade", "--all", "-y"]).await.unwrap();
    assert!(
        records()
            .await
            .iter()
            .any(|r| r.bundle_id == "acme/standalone" && r.version == "2.0.0")
    );

    let secondary = cwd.join("secondary");
    let federated = release(&secondary, "federated", "1.0.0", &["acme/leaf"], false);
    bundle(&secondary, "federated", &[federated], "local");
    let secondary_url = reqwest::Url::from_directory_path(&secondary).unwrap();
    cli(&["registry", "add", "secondary", secondary_url.as_str()])
        .await
        .unwrap();
    cli(&["install", "acme/federated", "--scope", "project", "-y"])
        .await
        .unwrap();
    let project = cwd.join(".hya/bundles");
    assert!(crate::project_install::find_project_bundle(&project, "acme/federated").is_ok());
    assert!(crate::project_install::find_project_bundle(&project, "acme/leaf").is_ok());
    cli(&["registry", "remove", "secondary"]).await.unwrap();

    let target = ArtifactTarget::current().unwrap();
    let mut native = release(&root, "native", "1.0.0", &[], true);
    let mut matching = native.clone();
    native["artifacts"][0]["abi_digest"] = json!("0".repeat(64));
    native["source"] = json!({
        "git_url": "https://example.com/native", "commit": "abc", "crate_dir": ".",
        "abi_version": target.abi_version
    });
    matching["artifacts"]
        .as_array_mut()
        .unwrap()
        .insert(0, native["artifacts"][0].clone());
    bundle(&root, "native", &[native], "local");
    let err = cli(&["install", "acme/native", "-y"]).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref(),
        Some(RegistryError::NoMatchingNativeArtifact {
            has_source_recipe: true,
            ..
        })
    ));
    bundle(&root, "native", &[matching], "local");
    cli(&["install", "acme/native", "-y"]).await.unwrap();

    #[cfg(unix)]
    Box::pin(check_native_fallback(&root, &target)).await;

    let mut cyclic = release(&root, "cyclic", "1.0.0", &[], false);
    cyclic["requires"] = json!(["acme/cyclic"]);
    bundle(&root, "cyclic", &[cyclic.clone()], "local");
    assert!(
        cli(&["install", "acme/cyclic", "-y"])
            .await
            .unwrap_err()
            .to_string()
            .contains("cyclic registry dependency")
    );
    cyclic["requires"] = json!([]);
    cyclic["artifacts"][0]["sha256"] = json!("0".repeat(64));
    bundle(&root, "cyclic", &[cyclic], "local");
    assert!(
        cli(&["install", "acme/cyclic", "-y"])
            .await
            .unwrap_err()
            .to_string()
            .contains("SHA-256 mismatch")
    );

    cli(&["registry", "add", "official", &url]).await.unwrap();
    let strict_install = ["install", "acme/leaf", "--registry", "official", "-y"];
    assert!(
        cli(&strict_install)
            .await
            .unwrap_err()
            .to_string()
            .contains("advisories_url")
    );
    write_json(
        &root.join(".well-known/hya-registry.json"),
        &json!({
            "protocol_version": 1, "name": "official", "index_url": "v1/index.json",
            "bundle_url_template": "v1/bundles/{publisher}/{name}.json",
            "profile_url_template": "v1/profiles/{name}.json",
            "advisories_url": "v1/advisories.json",
        }),
    );
    assert!(
        cli(&strict_install)
            .await
            .unwrap_err()
            .to_string()
            .contains("advisories are missing")
    );
    cli(&["registry", "remove", "official"]).await.unwrap();

    let mut signed = release(&root, "signed", "1.0.0", &["acme/leaf"], false);
    let artifact = &mut signed["artifacts"][0];
    let archive = fs::read(root.join(artifact["download_url"].as_str().unwrap())).unwrap();
    let (artifact_root, artifact_proof) = signed_fixture(&archive);
    artifact["sigstore_bundle_url"] = json!("v1/artifacts/signed.sigstore.json");
    let signature = root.join("v1/artifacts/signed.sigstore.json");
    write(&signature, "{}");
    bundle(&root, "signed", std::slice::from_ref(&signed), "official");
    let advisories = serde_json::to_vec(&json!({
        "schema_version": 1, "generated_at": "2025-01-01T00:00:02Z",
        "advisories": [{
            "bundle_id": "acme/standalone", "version": "1.0.0",
            "sha256": standalone["artifacts"][0]["sha256"],
            "severity": "high", "reason": "fixture yank",
        }]
    }))
    .unwrap();
    let (trust_root, proof) = signed_advisories(&advisories);
    let mut roots: Value = serde_json::from_str(&artifact_root).unwrap();
    let advisory_root: Value = serde_json::from_str(&trust_root).unwrap();
    for key in ["tlogs", "ctlogs", "certificateAuthorities"] {
        roots[key]
            .as_array_mut()
            .unwrap()
            .extend(advisory_root[key].as_array().unwrap().iter().cloned());
    }
    write_json(&cwd.join("root.json"), &roots);
    write(&root.join("v1/advisories.json"), advisories);
    write(&root.join("v1/advisories.json.sigstore.json"), proof);
    assert!(cli(&["install", "acme/signed", "-y"]).await.is_err());
    write(&signature, artifact_proof);
    cli(&["install", "acme/signed", "-y"]).await.unwrap();
    assert!(
        records()
            .await
            .iter()
            .any(|r| r.bundle_id == "acme/signed" && r.trust_tier == TrustTier::Official)
    );

    bundle(&root, "leaf", std::slice::from_ref(&leaf), "verified");
    cli(&["registry", "add", "official", &url]).await.unwrap();
    assert!(
        cli(&strict_install)
            .await
            .unwrap_err()
            .to_string()
            .contains("official artifact acme/leaf requires a Sigstore bundle")
    );
    cli(&["registry", "remove", "official"]).await.unwrap();
    let error = cli(&["install", "acme/signed", "--require-official", "-y"])
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("official artifact acme/leaf requires a Sigstore bundle"),
        "{error:#}"
    );

    // A publisher's signed archive prerequisites cannot be suppressed in registry metadata.
    let mut omitted = signed.clone();
    omitted["requires"] = json!([]);
    bundle(&root, "signed", &[omitted], "official");
    let error = cli(&["install", "acme/signed", "-y"]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("omits archive prerequisite acme/leaf"),
        "{error:#}"
    );

    let next = release(&root, "signed", "2.0.0", &[], false);
    bundle(&root, "signed", &[signed, next], "verified");
    let error = cli(&["upgrade", "acme/signed", "-y"]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("official artifact acme/signed requires a Sigstore bundle"),
        "{error:#}"
    );
    assert!(
        records()
            .await
            .iter()
            .any(|record| record.bundle_id == "acme/signed"
                && record.version == "1.0.0"
                && record.trust_tier == TrustTier::Official)
    );

    assert!(
        cli(&["install", "acme/standalone@1.0.0", "-y"])
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture yank")
    );

    cli(&[
        "mirror",
        "--profile",
        "default",
        "--target",
        &target.target,
        "--out",
        "mirror",
    ])
    .await
    .unwrap();
    cli(&["registry", "remove", "test"]).await.unwrap();
    server.abort();
    let _ = server.await;

    for name in ["top", "middle", "leaf"] {
        cli(&["remove", &format!("acme/{name}"), "-y"])
            .await
            .unwrap();
    }
    let url = reqwest::Url::from_directory_path(cwd.join("mirror")).unwrap();
    cli(&[
        "install",
        "--profile",
        "default",
        "--registry",
        url.as_str(),
        "-y",
    ])
    .await
    .unwrap();
    assert!(records().await.iter().any(|r| r.bundle_id == "acme/top"));

    let mirror_feed = cwd.join("mirror/v1/advisories.json");
    let mut older: Value = serde_json::from_slice(&fs::read(&mirror_feed).unwrap()).unwrap();
    older["generated_at"] = json!("2025-01-01T00:00:01Z");
    let older = serde_json::to_vec(&older).unwrap();
    let (trust_root, proof) = signed_advisories(&older);
    write(&cwd.join("root.json"), trust_root);
    write(&mirror_feed, older);
    write(&cwd.join("mirror/v1/advisories.json.sigstore.json"), proof);
    let error = cli(&[
        "install",
        "--profile",
        "default",
        "--registry",
        url.as_str(),
        "-y",
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("advisory rollback"), "{error:#}");
}

#[tokio::test]
async fn native_registry_and_git_source_builds_use_the_released_sdk() {
    use std::process::{Command, Stdio};

    const CHILD: &str = "HYA_TEST_NATIVE_SOURCE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let scratch = tempfile::tempdir().unwrap();
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let sdk = scratch.path().join("sdk");
        let generated = Command::new(env!("CARGO"))
            .current_dir(workspace)
            .args([
                "run",
                "--locked",
                "--offline",
                "-p",
                "xtask",
                "--",
                "package-abi-sdk",
                "--out",
            ])
            .arg(&sdk)
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let archive = sdk
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "gz"))
            .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli::install::tests::remote::native_registry_and_git_source_builds_use_the_released_sdk", "--nocapture"])
            .current_dir(scratch.path())
            .env(CHILD, "1")
            .env("RUST_MIN_STACK", "8388608")
            .env("CARGO_NET_OFFLINE", "true")
            .env("RUSTUP_TOOLCHAIN", hya_runtime_abi::RUSTC_VERSION.split_whitespace().nth(1).unwrap())
            .env("HYA_ABI_SDK_ARCHIVE", archive)
            .env_remove("HYA_ABI_SDK_DIR")
            .env("HYA_NATIVE_BUILD_TARGET_DIR", scratch.path().join("target"))
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env_remove("HYA_HOME")
            .env("XDG_CONFIG_HOME", scratch.path().join("config"))
            .env("XDG_DATA_HOME", scratch.path().join("data"))
            .env("XDG_CACHE_HOME", scratch.path().join("cache"))
            .stdin(Stdio::null())
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let cwd = std::env::current_dir().unwrap();
    let repo = cwd.join("repo");
    let registry = cwd.join("registry");
    fs::create_dir_all(&registry).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry_url = format!("http://{}", listener.local_addr().unwrap());
    let registry_root = registry.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        serve_file(registry_root.clone(), Arc::default(), uri, headers)
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    cli(&["registry", "add", "source-fixture", &registry_url])
        .await
        .unwrap();
    let git_url = reqwest::Url::from_directory_path(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    write(
        &repo.join("Cargo.toml"),
        r#"
[package]
name = "source_fixture"
version = "0.0.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
hya-runtime-abi = "=0.0.0"
"#,
    );
    write(
        &repo.join("src/lib.rs"),
        "hya_runtime_abi::export_native_bundle_v2!(|_ctx, _out| { Ok::<(), String>(()) });",
    );
    let identity = |name: &str| {
        format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, publisher: acme, version: 1.0.0 }}\nruntime: {{ kind: native, abi_version: 2, library: libfixture.so }}\n"
        )
    };
    write(&repo.join("bundle.yaml"), identity("source-fixture"));
    git(&["init", "--quiet"]);
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "source fixture",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    bundle(
        &registry,
        "source-fixture",
        &[json!({
            "version": "1.0.0", "published_at": "2026-01-01T00:00:00Z", "requires": [],
            "runtime_kind": "native", "artifacts": [],
            "source": { "git_url": git_url.as_str(), "commit": commit, "crate_dir": ".", "abi_version": 2 }
        })],
        "local",
    );
    let args = [
        "install",
        "acme/source-fixture",
        "--registry",
        "source-fixture",
        "--from-source",
    ];
    let refused = cli(&args).await.unwrap_err().to_string();
    assert!(refused.contains("require -y"), "{refused}");
    assert!(!cwd.join("target").exists());
    cli(&[args.as_slice(), &["-y"]].concat()).await.unwrap();

    write(&repo.join("bundle.yaml"), identity("direct-fixture"));
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "direct fixture",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    let spec = format!("git:{git_url}#{commit}");
    cli(&[
        "install",
        &spec,
        "--registry",
        "source-fixture",
        "--auto-toolchain",
        "-y",
    ])
    .await
    .unwrap();

    let registry = crate::admin::existing_registry().await.unwrap().unwrap();
    let installed = registry.snapshot_with_catalogs().await.unwrap().bundles;
    assert_eq!(installed.len(), 2);
    for loaded in installed {
        assert_eq!(loaded.trust_tier, TrustTier::Local);
        let artifact = loaded.prepared.bundles()[0]
            .runtime()
            .unwrap()
            .native_artifact
            .as_ref()
            .unwrap();
        assert_eq!(artifact.abi_digest, hya_runtime_abi::abi_digest_v2_hex());
        assert_eq!(artifact.target, hya_runtime_abi::TARGET_TRIPLE);
    }
    server.abort();
}
