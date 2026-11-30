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
    let mut files = Vec::new();
    let runtime = if native {
        manifest.push_str("runtime: { kind: native, abi_version: 2, library: libfixture.so }\n");
        files.push(SourceFile::new("libfixture.so", b"fixture".to_vec()));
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
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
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
    cli(&["registry", "remove", "official"]).await.unwrap();
    cli(&["registry", "add", "test", &url]).await.unwrap();
    cli(&["registry", "list", "--json"]).await.unwrap();
    cli(&["registry", "refresh", "test"]).await.unwrap();
    cli(&["search", "top", "--remote"]).await.unwrap();
    assert_eq!(conditional.load(Ordering::Relaxed), 1);
    cli(&["info", "acme/top", "--registry", "test"])
        .await
        .unwrap();
    cli(&[
        "install",
        "--profile",
        "default",
        "--registry",
        "test",
        "-y",
    ])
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
    cli(&["install", "acme/federated", "--project", "-y"])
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

    let mut cyclic = release(&root, "cyclic", "1.0.0", &["acme/cyclic"], false);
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

    let mut signed = release(&root, "signed", "1.0.0", &[], false);
    let artifact = &mut signed["artifacts"][0];
    let archive = fs::read(root.join(artifact["download_url"].as_str().unwrap())).unwrap();
    let (trust_root, proof) = signed_fixture(&archive);
    write(&cwd.join("root.json"), trust_root);
    artifact["sigstore_bundle_url"] = json!("v1/artifacts/signed.sigstore.json");
    let signature = root.join("v1/artifacts/signed.sigstore.json");
    write(&signature, "{}");
    bundle(&root, "signed", &[signed], "official");
    assert!(cli(&["install", "acme/signed", "-y"]).await.is_err());
    write(&signature, proof);
    cli(&["install", "acme/signed", "-y"]).await.unwrap();
    assert!(
        records()
            .await
            .iter()
            .any(|r| r.bundle_id == "acme/signed" && r.trust_tier == TrustTier::Official)
    );

    let advisories = serde_json::to_vec(&json!({
        "schema_version": 1, "generated_at": "",
        "advisories": [{
            "bundle_id": "acme/standalone", "version": "1.0.0",
            "sha256": standalone["artifacts"][0]["sha256"],
            "severity": "high", "reason": "fixture yank",
        }]
    }))
    .unwrap();
    let (trust_root, proof) = signed_advisories(&advisories);
    write(&cwd.join("root.json"), trust_root);
    write(&root.join("v1/advisories.json"), advisories);
    write(&root.join("v1/advisories.json.sigstore.json"), proof);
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
}
