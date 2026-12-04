//! Exercise the update CLI against local release and bundle mirrors. A
//! separate binary: it needs a process where no test installed the bundle
//! source preparer.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

#[path = "it/common.rs"]
mod common;

use common::hya_bin;
use std::{
    fs,
    io::Cursor,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::Path,
    process::{Command, Output},
};

use hya_backend::app::bundle_registry::BundleRegistry;
use hya_bundle::{
    BundleSource, PREPARED_ARCHIVE_ENTRY, SourceFile,
    validation::{digest_bytes, set_bundle_digest},
};
use serde_json::json;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};

fn write(path: &Path, text: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn executable(path: &Path, text: &str) {
    write(path, text);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn succeeded(output: Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn release(root: &Path, version: &str, restart_fails: bool) {
    let target = hya_version::TARGET;
    let name = format!("hya-{version}-{target}");
    let package = root.join(&name);
    let restart = if restart_fails {
        "printf '%s' attempted > \"$HYA_TEST_RESTART_MARKER\"; exit 42"
    } else {
        "exit 1"
    };
    executable(
        &package.join("bin/hya"),
        &format!(
            "#!/bin/sh\ncase \"$1\" in\nupdate-preflight)\n  case \"$0\" in */.hya-update-stage.*/bin/hya) ;; *) exit 2;; esac\n  exec \"$HYA_TEST_REAL_HYA\" \"$@\";;\n--version) echo 'hya {version}';;\n*) case \"$*\" in *' server restart') {restart} ;; *) exit 1;; esac;;\nesac\n"
        ),
    );
    executable(&package.join("lib/hya/bin/bun"), "#!/bin/sh\nexit 0\n");
    write(&package.join("lib/hya/bun-adapter/build"), version);
    write(
        &package.join("lib/hya/tui/frontend-version.ts"),
        format!("export const frontendVersion = \"{version}\"\n"),
    );
    write(&package.join("lib/hya/tui-web/build"), version);
    write(&package.join("bundles/hya-shipped.hyabundle"), version);

    let dir = root.join(format!("download/v{version}"));
    fs::create_dir_all(&dir).unwrap();
    let filename = format!("{name}.tar.gz");
    let archive = dir.join(&filename);
    succeeded(
        Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg(&name)
            .current_dir(root)
            .output()
            .unwrap(),
    );
    write(
        &dir.join("SHA256SUMS"),
        format!(
            "{}  {filename}\n",
            digest_bytes(&fs::read(&archive).unwrap())
        ),
    );
}

fn library_fixture() -> Vec<u8> {
    if cfg!(target_os = "macos") {
        let cpu = if cfg!(target_arch = "aarch64") {
            0x0100_000cu32
        } else {
            0x0100_0007
        };
        let mut bytes = vec![0; 32];
        bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        bytes[4..8].copy_from_slice(&cpu.to_le_bytes());
        bytes[12..16].copy_from_slice(&6u32.to_le_bytes());
        bytes
    } else {
        let mut bytes = vec![0; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[16] = 3;
        bytes[18] = if cfg!(target_arch = "aarch64") {
            0xb7
        } else {
            0x3e
        };
        bytes
    }
}

/// The prepared payload and source manifest of a native bundle at ABI `major`.
fn native_parts(id: &str, major: u32) -> (Vec<u8>, String) {
    let source = BundleSource::new(
        id,
        vec![
            SourceFile::new(
                "bundle.yaml",
                format!(
                    "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, publisher: test, version: 1.0.0 }}\nruntime: {{ kind: native, abi_version: 3, library: libfixture.so }}\n"
                )
                .into_bytes(),
            ),
            SourceFile::new("libfixture.so", library_fixture()),
        ],
    );
    let (catalog, files) = hya_bundle::prepare::package_closure_with_prepared(&source).unwrap();
    let catalog = catalog
        .with_native_artifact(hya_native_v3_wire::domain::bundle::PreparedNativeArtifact {
            target: hya_version::TARGET.into(),
            abi_version: 3,
            abi_digest: String::new(),
            rustc: hya_version::RUSTC.into(),
            library_sha256: digest_bytes(
                files
                    .iter()
                    .find(|file| file.path() == "libfixture.so")
                    .unwrap()
                    .bytes(),
            ),
        })
        .unwrap();
    let mut bundle = catalog.bundles()[0].clone();
    let runtime = bundle.runtime.as_mut().unwrap();
    runtime.abi_version = Some(major);
    let metadata = runtime.native_artifact.as_mut().unwrap();
    metadata.abi_version = major;
    if major < 3 {
        metadata.abi_digest = "1".repeat(64);
    }
    set_bundle_digest(&mut bundle).unwrap();
    let prepared = serde_json::to_vec(&bundle).unwrap();
    let manifest = String::from_utf8(
        files
            .iter()
            .find(|file| file.path() == "bundle.yaml")
            .unwrap()
            .bytes()
            .to_vec(),
    )
    .unwrap()
    .replace("abi_version: 3", &format!("abi_version: {major}"));
    (prepared, manifest)
}

fn native_package(id: &str, major: u32) -> Vec<u8> {
    let (prepared, manifest) = native_parts(id, major);
    let library = library_fixture();
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer.set_encrypt_header(false);
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    for (name, bytes) in [
        (PREPARED_ARCHIVE_ENTRY, prepared.as_slice()),
        ("bundle.yaml", manifest.as_bytes()),
        ("libfixture.so", library.as_slice()),
    ] {
        writer
            .push_archive_entry(ArchiveEntry::new_file(name), Some(Cursor::new(bytes)))
            .unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn publish(registry: &Path, name: &str, bytes: &[u8]) {
    write(
        &registry.join(".well-known/hya-registry-v2.json"),
        json!({
            "protocol_version": 2, "name": "fixture", "index_url": "v2/index.json",
            "bundle_url_template": "v2/bundles/{publisher}/{name}.json",
            "profile_url_template": "v2/profiles/{name}.json",
        })
        .to_string(),
    );
    let path = format!("v2/artifacts/{name}.hyabundle");
    write(&registry.join(&path), bytes);
    let manifest = json!({
        "schema_version": 2, "id": format!("test/{name}"), "publisher": "test", "trust_tier": "local",
        "versions": [{
            "version": "1.0.0", "published_at": "2026-01-01T00:00:00Z", "requires": [],
            "runtime_kind": "native",
            "artifacts": [{
                "target": hya_version::TARGET, "abi_major": 3,
                "filename": format!("{name}.hyabundle"), "download_url": path,
                "sha256": digest_bytes(bytes), "size_bytes": bytes.len(),
            }],
        }],
    });
    write(
        &registry.join(format!("v2/bundles/test/{name}.json")),
        manifest.to_string(),
    );
}

#[tokio::test]
async fn update_preflights_the_staged_release_and_rolls_back_restart_failure() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let prefix = root.join("prefix");
    let mirror = root.join("registry");
    let releases = root.join("releases");
    let registry_url = reqwest::Url::from_directory_path(&mirror).unwrap();
    let release_url = reqwest::Url::from_directory_path(&releases).unwrap();
    let db = root.join("daemon.db");
    let restart_marker = root.join("restart.marker");
    let hya_bin = hya_bin();
    let hya = || {
        let mut cmd = Command::new(&hya_bin);
        cmd.arg("--db")
            .arg(&db)
            .current_dir(root)
            .env("HYA_TEST_RESTART_MARKER", &restart_marker)
            .env("HYA_TEST_REAL_HYA", &hya_bin)
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("HYA_TARGET", hya_version::TARGET)
            .env("HYA_RELEASES_URL", release_url.as_str())
            .env_remove("HYA_HOME")
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"));
        cmd
    };
    let update = |version: &str| {
        hya()
            .args([
                "update",
                "--version",
                version,
                "--registry",
                registry_url.as_str(),
                "--prefix",
            ])
            .arg(&prefix)
            .output()
            .unwrap()
    };
    release(&releases, "9.9.1", false);
    succeeded(update("9.9.1"));

    let registry_path = root.join("data/hya/bundles/registry.sqlite3");
    fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    seed_retired(&registry_path, "test/first", 2).await;
    seed_retired(&registry_path, "test/second", 2).await;
    registry
        .set_bundle_enabled("test/second", false)
        .await
        .unwrap();
    let before = registry.snapshot().await.unwrap();

    let executable = prefix.join("bin/hya");
    let original = fs::read(&executable).unwrap();
    let original_inode = fs::metadata(&executable).unwrap().ino();
    write(&prefix.join("bin/user-script"), "foreign file");
    let same_release = update("9.9.1");
    assert!(String::from_utf8_lossy(&same_release.stdout).contains("already installed"));
    succeeded(same_release);
    assert_eq!(fs::metadata(&executable).unwrap().ino(), original_inode);

    release(&releases, "9.9.2", false);
    publish(&mirror, "first", &native_package("test/first", 3));
    let rejected = update("9.9.2");
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("native bundles incompatible") && error.contains("test/second"),
        "{error}"
    );
    assert_eq!(fs::read(&executable).unwrap(), original);
    assert_eq!(fs::metadata(&executable).unwrap().ino(), original_inode);
    assert_eq!(
        fs::read_to_string(prefix.join("lib/hya/tui-web/build")).unwrap(),
        "9.9.1"
    );
    assert_eq!(
        fs::read_to_string(prefix.join("bundles/hya-shipped.hyabundle")).unwrap(),
        "9.9.1"
    );
    assert_eq!(
        registry.snapshot().await.unwrap().generation,
        before.generation
    );

    publish(&mirror, "second", &native_package("test/second", 3));
    // Preserve the stored official tier even if the original proof cannot be reverified.
    let sql = sqlx::SqlitePool::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE installed_bundle SET trust_tier = 'official' WHERE bundle_id = 'test/first'",
    )
    .execute(&sql)
    .await
    .unwrap();
    let rejected = update("9.9.2");
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("test/first") && error.contains("must declare advisories_url"),
        "{error}"
    );
    assert_eq!(fs::metadata(&executable).unwrap().ino(), original_inode);
    assert_eq!(
        registry.snapshot().await.unwrap().generation,
        before.generation
    );
    sqlx::query("UPDATE installed_bundle SET trust_tier = 'local' WHERE bundle_id = 'test/first'")
        .execute(&sql)
        .await
        .unwrap();
    sql.close().await;

    let daemon = || {
        let mut cmd = hya();
        cmd.arg("server");
        cmd
    };
    succeeded(daemon().arg("start").output().unwrap());
    let daemon = DaemonGuard(daemon());
    release(&releases, "9.9.3", true);
    let rejected = update("9.9.3");
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("restored previous hya release and bundle registry"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(&restart_marker).unwrap(), "attempted");
    assert_eq!(fs::metadata(&executable).unwrap().ino(), original_inode);
    assert_eq!(fs::read(&executable).unwrap(), original);
    assert_eq!(
        fs::read_to_string(prefix.join("lib/hya/tui-web/build")).unwrap(),
        "9.9.1"
    );
    assert_eq!(
        fs::read_to_string(prefix.join("bundles/hya-shipped.hyabundle")).unwrap(),
        "9.9.1"
    );
    let restored = registry.snapshot().await.unwrap();
    assert_eq!(restored.bundles, before.bundles);
    assert_eq!(restored.generation, before.generation + 2);
    drop(daemon);

    succeeded(update("9.9.2"));
    assert_ne!(fs::read(executable).unwrap(), original);
    let after = registry.snapshot_with_catalogs().await.unwrap();
    assert_eq!(after.generation, restored.generation + 1);
    assert_eq!(after.bundles.len(), 2);
    for loaded in after.bundles {
        assert_eq!(loaded.record.version, "1.0.0");
        assert_eq!(
            loaded.prepared.bundles()[0]
                .runtime()
                .unwrap()
                .native_artifact
                .as_ref()
                .unwrap()
                .abi_version,
            3
        );
    }
    release(&releases, "9.9.4", false);
    succeeded(update("9.9.4"));
    assert_eq!(
        registry.snapshot().await.unwrap().generation,
        after.generation,
        "activating a different release with the same ABI must skip native replacement"
    );
    assert!(
        registry
            .disabled_bundle_ids()
            .await
            .unwrap()
            .contains("test/second")
    );
    assert_eq!(
        fs::read_to_string(prefix.join("bin/user-script")).unwrap(),
        "foreign file"
    );
    assert!(!fs::read_dir(&prefix).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".hya-update-stage.")
    }));
}

struct DaemonGuard(Command);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(output) = self.0.args(["stop", "--force"]).output()
            && !output.status.success()
        {
            eprintln!(
                "stop update fixture daemon: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

async fn seed_retired(path: &Path, id: &str, major: u32) {
    // Simulate a row written before this host retired the ABI, bypassing today's
    // installer and using the on-disk schema and canonical prepared payload.
    // Source preparation rejects retired majors, so decode the payload as stored.
    let (bytes, _) = native_parts(id, major);
    let prepared = hya_bundle::PreparedCatalog::decode(&bytes, &digest_bytes(&bytes)).unwrap();
    let sql = sqlx::SqlitePool::connect(path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO installed_bundle
         (bundle_id, version, publisher, source_digest, prepared_digest, prepared_bytes, installed_at)
         VALUES (?, '1.0.0', 'test', ?, ?, ?, 1)",
    )
    .bind(id)
    .bind(vec![major as u8; 32])
    .bind(prepared.digest())
    .bind(prepared.bytes())
    .execute(&sql)
    .await
    .unwrap();
    sql.close().await;
}

#[tokio::test]
async fn legacy_registry_rows_list_remove_and_upgrade_at_equal_semver() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("hya");
    let registry_path = home.join("data/bundles/registry.sqlite3");
    fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    let mirror = scratch.path().join("mirror");
    let mirror_url = reqwest::Url::from_directory_path(&mirror).unwrap();
    let hya = |args: &[&str]| {
        Command::new(hya_bin())
            .env("HYA_HOME", &home)
            .env_remove("HYA_BUILTIN_BUNDLES")
            .current_dir(scratch.path())
            .args(args)
            .output()
            .unwrap()
    };
    for (id, major) in [
        ("test/legacy-one", 1),
        ("test/legacy-two", 2),
        ("test/remove", 2),
    ] {
        seed_retired(&registry_path, id, major).await;
    }
    for (name, major) in [("legacy-one", 1), ("legacy-two", 2)] {
        let id = format!("test/{name}");
        let path = scratch.path().join(format!("{name}.hyabundle"));
        write(&path, native_package(&id, major));
        for output in [
            hya(&["bundle", "install", path.to_str().unwrap(), "-y"]),
            hya(&["--bundles", &id, "--model", "hya/offline", "exec", "hello"]),
        ] {
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                error.contains(&format!("native ABI {major} is retired")),
                "{error}"
            );
            assert!(error.contains("hya bundle upgrade --all -y"), "{error}");
            assert!(
                error.contains("docs/extend/native-abi-migration.md"),
                "{error}"
            );
        }
        publish(&mirror, name, &native_package(&id, 3));
    }
    let list = hya(&["bundle", "list", "--scope", "user", "--json"]);
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let listing = String::from_utf8(list.stdout).unwrap();
    for id in ["test/legacy-one", "test/legacy-two", "test/remove"] {
        assert!(listing.contains(id), "{listing}");
    }
    succeeded(hya(&[
        "bundle",
        "remove",
        "test/remove",
        "--scope",
        "user",
        "-y",
    ]));
    assert!(
        registry
            .snapshot()
            .await
            .unwrap()
            .bundles
            .iter()
            .all(|record| record.bundle_id != "test/remove")
    );

    succeeded(hya(&[
        "bundle",
        "upgrade",
        "--all",
        "-y",
        "--registry",
        mirror_url.as_str(),
    ]));
    let installed = registry.snapshot_with_catalogs().await.unwrap();
    assert!(installed.unreadable.is_empty());
    assert_eq!(installed.bundles.len(), 2);
    for loaded in installed.bundles {
        assert_eq!(loaded.record.version, "1.0.0");
        assert_eq!(
            loaded.prepared.bundles()[0].runtime().unwrap().abi_version,
            Some(3)
        );
    }
}
