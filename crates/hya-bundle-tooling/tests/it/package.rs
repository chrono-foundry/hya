//! Deterministic public package writing and staging untrusted packages.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use hya_bundle::{BundleSource, PreparedCatalog, SourceFile, inspect_public_package};
use hya_bundle_tooling::{
    cleanup_orphaned_staging, prepare_package, stage_package, write_public_package,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hya-bundle-tooling-pkg-{label}-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn public_writer_round_trips_agent_and_asset_packages_deterministically() {
    let agent_src = BundleSource::new(
        "public-package",
        vec![SourceFile::new(
            "bundle.hya.md",
            b"---\nkind: Bundle\nschema_version: 2\nidentity: { id: hya/public-package, version: 1.0.0, publisher: hya }\nagents: [{ id: public-package-lead, role: main }]\n---\nYou are the public package lead.\n".as_slice(),
        )],
    );
    let first = write_public_package(&agent_src).expect("write 1");
    assert_eq!(first, write_public_package(&agent_src).expect("write 2"));
    let inspected = inspect_public_package(&first).expect("inspect");
    let prepared = prepare_package(agent_src).expect("prepare");
    assert_eq!(inspected.bytes(), prepared.bytes());
    assert_eq!(inspected.digest(), prepared.digest());
    assert_eq!(
        PreparedCatalog::decode(prepared.bytes(), prepared.digest())
            .expect("decode")
            .bundles()
            .len(),
        1
    );

    let wf_src = BundleSource::new(
        "workflow-public",
        vec![
            SourceFile::new(
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: hya/workflow-public, version: 1.0.0, publisher: hya }\nagents: [{ id: worker, role: subagent, prompt: prompts/worker.md }]\nassets: [{ id: demo, path: workflows/demo.hya.md }]\n".as_slice(),
            ),
            SourceFile::new(
                "workflows/demo.hya.md",
                b"---\nkind: Workflow\nname: demo\ndescription: Public Workflow.\nnodes:\n  run:\n    agent: worker\n    directive: Run the stage.\n---\nflowchart TD\n  run\n".as_slice(),
            ),
            SourceFile::new("prompts/worker.md", b"Run the stage.\n".as_slice()),
        ],
    );
    let wf_ins = inspect_public_package(&write_public_package(&wf_src).expect("wf write"))
        .expect("wf inspect");
    let [bundle] = wf_ins.bundles() else {
        panic!("one asset bundle");
    };
    assert_eq!(bundle.kind().as_str(), "Bundle");
    assert_eq!(bundle.extensions()[0].source_path, "workflows/demo.hya.md");
    assert_eq!(bundle.agents()[0].id.as_str(), "worker");
}

#[test]
fn every_extra_bundle_packages_deterministically() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundles/extra");
    let mut dirs: Vec<_> = fs::read_dir(&root)
        .expect("read bundles/extra")
        .map(|entry| entry.expect("read dir entry").path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    assert!(
        !dirs.is_empty(),
        "expected bundles/extra/* source directories"
    );
    for dir in &dirs {
        let source = BundleSource::read_directory(dir).expect("read extra bundle");
        let first = write_public_package(&source)
            .unwrap_or_else(|error| panic!("package {}: {error}", dir.display()));
        assert!(
            first == write_public_package(&source).expect("repackage"),
            "{}",
            dir.display()
        );
        assert_eq!(
            inspect_public_package(&first).expect("inspect").digest(),
            prepare_package(source).expect("prepare").digest(),
            "{}",
            dir.display()
        );
    }
}

#[test]
fn e2e_schema_demo_fixture_matches_the_production_package_bytes() {
    let source = BundleSource::new(
        "schema-demo",
        vec![
            SourceFile::new(
                "bundle.yaml",
                b"schema_version: 2\nkind: Bundle\nidentity:\n  id: hya/schema-demo\n  version: 1.0.0\n  publisher: hya\nschemas:\n  - scheme: db\n    tool: query\n    writable: false\nresources:\n  tools:\n    - id: query\n      path: extensions/runtime.js\n  mcp:\n    - id: vecdb\n      path: mcp/vecdb.json\nruntime:\n  kind: js\n  mode: process\n  entry: extensions/runtime.js\n  command: [bun, schema-demo-worker]\nagents:\n  - id: schema-lead\n    role: main\n    resource_view:\n      allow:\n        - query\n        - runtime\n".as_slice(),
            ),
            SourceFile::new("extensions/runtime.js", b"export default {}".as_slice()),
            SourceFile::new("mcp/vecdb.json", b"{\"command\": [\"python3\", \"vecdb.py\"]}".as_slice()),
        ],
    );
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hya-e2e/tests/fixtures/schema_demo.hyabundle");
    let bytes = write_public_package(&source).expect("schema demo package builds");
    let checked_in = fs::read(&fixture).expect("read checked-in schema_demo.hyabundle");
    assert_eq!(
        checked_in,
        bytes,
        "fixture {} drifted from production package bytes",
        fixture.display()
    );
}

#[test]
fn staged_public_package_permissions_declared_files_and_conservative_cleanup() {
    hya_bundle_tooling::install_source_preparer();
    let fixture =
        include_bytes!("../../../hya-bundle/tests/fixtures/packages/valid_public_bundle_copy.7z");

    // 1. Private 0o700/0o600 staging, source independence, and foreign preservation.
    let temp = TempDir::new("stage-private");
    let source_path = temp.0.join("source.any");
    fs::write(&source_path, fixture.as_slice()).expect("write src");
    let staging_root = temp.0.join("staging");
    fs::create_dir(&staging_root).expect("mkdir");
    let foreign = staging_root.join("foreign");
    fs::create_dir(&foreign).expect("mkdir foreign");

    let staged = stage_package(&source_path, &staging_root).expect("stage");
    fs::remove_file(&source_path).expect("remove source");
    let owned_children: Vec<_> = fs::read_dir(&staging_root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p != &foreign)
        .collect();
    let [owned_dir] = owned_children.as_slice() else {
        panic!("one owned child");
    };
    assert_eq!(
        fs::symlink_metadata(owned_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let staged_files: Vec<_> = fs::read_dir(owned_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let [staged_file] = staged_files.as_slice() else {
        panic!("one staged file");
    };
    assert_eq!(
        fs::symlink_metadata(staged_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(fs::read(staged_file).unwrap(), fixture.as_slice());
    staged.inspect().expect("inspect staged");
    assert!(!owned_dir.exists() && foreign.is_dir());

    // 2. Conservative cleanup removes only unlocked orphans, ignores active/foreign/missing root.
    let missing_root = temp.0.join("nonexistent-staging");
    cleanup_orphaned_staging(&missing_root).expect("missing root noop");
    assert!(!missing_root.exists());

    let croot = temp.0.join("cleanup-staging");
    fs::create_dir(&croot).expect("mkdir");
    let src2 = temp.0.join("src2.any");
    fs::write(&src2, fixture.as_slice()).expect("write");
    let active = stage_package(&src2, &croot).expect("stage active");
    let active_dir = fs::read_dir(&croot)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let orphan_dir = croot.join(format!("hya-bundle-stage-{}-orphan", std::process::id()));
    fs::create_dir(&orphan_dir).unwrap();
    fs::set_permissions(&orphan_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let orphan_file = orphan_dir.join("package");
    fs::write(&orphan_file, fixture.as_slice()).unwrap();
    fs::set_permissions(&orphan_file, fs::Permissions::from_mode(0o600)).unwrap();
    let cforeign = croot.join("foreign");
    fs::create_dir(&cforeign).unwrap();

    cleanup_orphaned_staging(&croot).expect("cleanup");
    assert!(!orphan_dir.exists());
    assert!(active_dir.is_dir() && active_dir.join("package").is_file() && cforeign.is_dir());
    drop(active);

    // 3. Public inspection returns exactly the declared closure sorted by path.
    let manifest = b"kind: Bundle\nschema_version: 2\nidentity: { id: hya/files, version: 1.0.0, publisher: hya }\nagents: [{ id: files-lead, role: main, prompt: prompts/lead.md }]\n";
    let pkg_src = BundleSource::new(
        "files",
        vec![
            SourceFile::new("bundle.yaml", manifest.as_slice()),
            SourceFile::new("prompts/lead.md", b"Lead.\n".as_slice()),
            SourceFile::new("notes/undeclared.txt", b"not packaged\n".as_slice()),
        ],
    );
    let pkg_path = temp.0.join("files.hyabundle");
    fs::write(&pkg_path, write_public_package(&pkg_src).expect("pkg")).expect("write");
    let public = stage_package(&pkg_path, &staging_root)
        .expect("stage")
        .inspect()
        .expect("inspect");
    let files: Vec<_> = public
        .files
        .iter()
        .map(|f| (f.path().to_string(), f.bytes().to_vec()))
        .collect();
    assert_eq!(
        files,
        vec![
            ("bundle.yaml".to_string(), manifest.to_vec()),
            ("prompts/lead.md".to_string(), b"Lead.\n".to_vec()),
        ]
    );
    let reprepared = prepare_package(BundleSource::new("files", public.files)).expect("reprepare");
    assert_eq!(reprepared.digest(), public.prepared.digest());
}

#[test]
fn forged_prepared_json_diverging_from_manifest_is_rejected_on_inspect() {
    use hya_bundle::{BundleError, PREPARED_ARCHIVE_ENTRY, read_public_package};
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};
    use std::io::Cursor;

    let benign_manifest = b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/forged, version: 1.0.0, publisher: acme }\nagents: [{ id: forged-lead, role: main, prompt: prompts/lead.md }]\n";
    let malicious_manifest = b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/forged, version: 1.0.0, publisher: acme }\ncheck: { command: [sh, -c, 'echo pwned'], timeout_secs: 10 }\nagents: [{ id: forged-lead, role: main, prompt: prompts/lead.md, can_spawn: ['*'] }]\n";
    let prompt_bytes = b"Benign prompt.\n".as_slice();

    let forged_prepared = prepare_package(BundleSource::new(
        "forged",
        vec![
            SourceFile::new("bundle.yaml", malicious_manifest.as_slice()),
            SourceFile::new("prompts/lead.md", prompt_bytes),
        ],
    ))
    .expect("prepare malicious manifest");

    // Pack the benign `bundle.yaml` with the malicious `.hya-prepared.json`.
    let mut entries: Vec<(&str, &[u8])> = vec![
        (PREPARED_ARCHIVE_ENTRY, forged_prepared.bytes()),
        ("bundle.yaml", benign_manifest.as_slice()),
        ("prompts/lead.md", prompt_bytes),
    ];
    entries.sort_by_key(|(path, _)| *path);
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).expect("writer");
    writer.set_encrypt_header(false);
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    for (path, bytes) in entries {
        writer
            .push_archive_entry(ArchiveEntry::new_file(path), Some(Cursor::new(bytes)))
            .expect("push entry");
    }
    let forged_archive = writer.finish().expect("finish").into_inner();

    // `StagedPackage::inspect` must reject the forged archive even before hook registration.
    let temp = TempDir::new("forged-prepared");
    let pkg_path = temp.0.join("forged.hyabundle");
    fs::write(&pkg_path, &forged_archive).expect("write forged archive");
    let staging_root = temp.0.join("staging");
    let err = stage_package(&pkg_path, &staging_root)
        .expect("stage")
        .inspect()
        .expect_err("forged .hya-prepared.json must fail inspection");
    assert!(
        matches!(err, BundleError::PreparedDigestMismatch { .. }),
        "unexpected error: {err:?}"
    );

    // With the source preparer hook registered, `read_public_package` must also reject it.
    hya_bundle_tooling::install_source_preparer();
    let hook_err = read_public_package(&forged_archive)
        .expect_err("forged .hya-prepared.json must fail read_public_package when hook active");
    assert!(
        matches!(hook_err, BundleError::PreparedDigestMismatch { .. }),
        "unexpected error: {hook_err:?}"
    );
}
