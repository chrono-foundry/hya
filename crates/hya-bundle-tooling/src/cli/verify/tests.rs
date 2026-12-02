#![allow(clippy::unwrap_used)]

#[test]
fn pack_writes_deterministic_archive_and_rejects_bad_paths() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src-bundle");
    std::fs::create_dir_all(src.join("commands")).unwrap();
    std::fs::create_dir_all(src.join("agents")).unwrap();
    std::fs::write(
        src.join("bundle.yaml"),
        "kind: Bundle\nschema_version: 2\nidentity: { id: acme/pack-demo, version: 1.2.3, publisher: acme }\nruntime: { kind: static }\nresources:\n  commands: [{ id: hello, path: commands/hello.md }]\nagents:\n  - path: agents/helper.md\n",
    )
    .unwrap();
    std::fs::write(
        src.join("commands/hello.md"),
        "---\nname: hello\ndescription: Say hi\n---\nHello $ARGUMENTS\n",
    )
    .unwrap();
    std::fs::write(
        src.join("agents/helper.md"),
        "---\nid: pack-helper\nrole: subagent\ndescription: Helper\n---\nBe helpful.\n",
    )
    .unwrap();
    // Undeclared test/readme file should not prevent packing.
    std::fs::write(src.join("README.md"), "# Demo\n").unwrap();

    let out_a = dir.path().join("out/a.hyabundle");
    let out_b = dir.path().join("out/b.hyabundle");
    super::pack(&src, &out_a).unwrap();
    super::pack(&src, &out_b).unwrap();
    let bytes_a = std::fs::read(&out_a).unwrap();
    let bytes_b = std::fs::read(&out_b).unwrap();
    assert_eq!(bytes_a, bytes_b);
    let inspected = hya_bundle::inspect_public_package(&bytes_a).unwrap();
    assert_eq!(inspected.bundles()[0].identity().id, "acme/pack-demo");
    assert_eq!(inspected.bundles()[0].commands().len(), 1);

    // Reject bad output extension and non-dir source.
    assert!(super::pack(&src, &dir.path().join("bad.zip")).is_err());
    assert!(super::pack(&out_a, &dir.path().join("c.hyabundle")).is_err());
}

#[test]
fn packaged_native_artifact_is_checked_without_loading_the_library() {
    use hya_bundle::{BundleSource, SourceFile};
    use hya_runtime_abi::{ABI_VERSION_V2, TARGET_TRIPLE, abi_digest_v2_hex};

    let source = BundleSource::new(
        "native-package",
        vec![
            SourceFile::new("bundle.yaml", b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/native, version: 1.2.3, publisher: acme }\nruntime: { kind: native, abi_version: 2, library: libexample.so }\n".to_vec()),
            SourceFile::new("libexample.so", crate::package::native_library_fixture(hya_runtime_abi::TARGET_TRIPLE)),
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.hyabundle");
    let bytes = crate::write_public_package(&source).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let inspection = crate::stage_package(&path, dir.path())
        .unwrap()
        .inspect()
        .unwrap();
    let bundle = &inspection.prepared.bundles()[0];
    super::verify_native_artifact(bundle).unwrap();
    let artifact = bundle.runtime().unwrap().native_artifact.clone().unwrap();
    assert_eq!(artifact.target, TARGET_TRIPLE);
    assert_eq!(artifact.abi_version, ABI_VERSION_V2);
    assert_eq!(artifact.abi_digest, abi_digest_v2_hex());

    let mutated = [SourceFile::new("libexample.so", {
        let mut bytes = crate::package::native_library_fixture(hya_runtime_abi::TARGET_TRIPLE);
        bytes.push(1);
        bytes
    })];
    let error = crate::package::validate_packaged_native(bundle, &mutated).unwrap_err();
    assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");

    for invalid in [
        b"fixture bytes".to_vec(),
        crate::package::native_library_fixture(if TARGET_TRIPLE.starts_with("aarch64-") {
            "x86_64-unknown-linux-gnu"
        } else {
            "aarch64-unknown-linux-gnu"
        }),
    ] {
        let invalid = source.clone().with_file("libexample.so", invalid);
        let error = crate::write_public_package(&invalid).unwrap_err();
        assert!(
            error.to_string().contains("native dynamic library"),
            "{error}"
        );
        let (catalog, files) = crate::package_closure_with_prepared(&invalid).unwrap();
        let mut metadata = artifact.clone();
        use sha2::{Digest as _, Sha256};
        metadata.library_sha256 = hex::encode(Sha256::digest(
            files
                .iter()
                .find(|file| file.path() == "libexample.so")
                .unwrap()
                .bytes(),
        ));
        let catalog = catalog.with_native_artifact(metadata).unwrap();
        std::fs::write(
            &path,
            crate::package::encode_public_package(&catalog, &files).unwrap(),
        )
        .unwrap();
        let error = crate::admin::inspect_installable(&path).unwrap_err();
        assert!(
            error.to_string().contains("native dynamic library"),
            "{error}"
        );
    }

    let prepared = hya_bundle_prepare::prepare_package(source).unwrap();
    let mut wrong_target = artifact.clone();
    wrong_target.target = if TARGET_TRIPLE == "aarch64-unknown-linux-musl" {
        "x86_64-unknown-linux-gnu"
    } else {
        "aarch64-unknown-linux-musl"
    }
    .into();
    let mut wrong_version = artifact.clone();
    wrong_version.abi_version = ABI_VERSION_V2 + 1;
    let mut wrong_digest = artifact;
    wrong_digest.abi_digest = "0".repeat(64);
    for (artifact, diagnostic) in [
        (wrong_target, "target mismatch"),
        (wrong_version, "ABI version mismatch"),
        (wrong_digest, "ABI digest mismatch"),
    ] {
        let prepared = prepared.with_native_artifact(artifact).unwrap();
        let error = super::verify_native_artifact(&prepared.bundles()[0]).unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
    }
}

#[test]
fn mach_o_headers_require_a_matching_dylib_slice() {
    use crate::package::{native_library_fixture, validate_native_library_bytes};
    let arm = "aarch64-apple-darwin";
    let intel = "x86_64-apple-darwin";
    let library = native_library_fixture(arm);
    assert!(validate_native_library_bytes(&library, arm).is_ok());
    assert!(validate_native_library_bytes(&library, intel).is_err());

    let mut fat = Vec::new();
    for word in [
        0xcafe_babeu32,
        1,
        0x0100_000c,
        0,
        28,
        library.len() as u32,
        0,
    ] {
        fat.extend(word.to_be_bytes());
    }
    fat.extend(&library);
    assert!(validate_native_library_bytes(&fat, arm).is_ok());
    assert!(validate_native_library_bytes(&fat, intel).is_err());
    assert!(validate_native_library_bytes(&fat[..28], arm).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn native_v3_packages_verify_requirements_without_loading_the_library() {
    use hya_bundle::{BundleSource, SourceFile};
    let dir = tempfile::tempdir().unwrap();
    for revision in [1, 2] {
        let source = BundleSource::new(
            "native-v3",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    format!(
                        "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/v3-demo, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: native, abi_version: 3, library: libfixture.so, encoding: protojson, required_interfaces: [{{ interface_id: 1, min_revision: {revision} }}] }}\n"
                    ),
                ),
                // This has a valid object header but cannot be dlopened.
                SourceFile::new(
                    "libfixture.so",
                    crate::package::native_library_fixture(hya_runtime_abi::TARGET_TRIPLE),
                ),
            ],
        );
        let path = dir.path().join("v3.hyabundle");
        std::fs::write(&path, crate::write_public_package(&source).unwrap()).unwrap();
        let public = crate::stage_package(&path, dir.path())
            .unwrap()
            .inspect()
            .unwrap();
        let bundle = &public.prepared.bundles()[0];
        let artifact = bundle.runtime().unwrap().native_artifact.as_ref().unwrap();
        assert_eq!(artifact.abi_version, 3);
        assert!(artifact.abi_digest.is_empty());
        let checked = crate::admin::run_self_check(&public).await;
        let verified = super::verify_native_artifact(bundle);
        if revision == 1 {
            assert_eq!(checked.unwrap(), crate::admin::SelfCheck::None);
            verified.unwrap();
        } else {
            for diagnostic in [
                checked.unwrap_err().to_string(),
                verified.unwrap_err().to_string(),
            ] {
                assert!(
                    diagnostic.contains("SessionStore revision 2"),
                    "{diagnostic}"
                );
            }
        }
    }
}

#[cfg(unix)]
mod directory_handshake {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../hya-tool-loader/tests/fixtures/build_v3.rs"
    ));

    #[tokio::test]
    async fn rejects_describe_requirements_that_differ_from_bundle_yaml() {
        let dir = tempfile::tempdir().unwrap();
        // This library requires SessionStore revision 1 and optionally uses CatalogReader revision 2.
        let library = compile_v3_fixture(dir.path(), 3);
        std::fs::write(dir.path().join("libfixture.so"), library).unwrap();
        for declarations in [
            "",
            "  required_interfaces: [{ interface_id: 2, min_revision: 1 }]\n  optional_interfaces: [{ interface_id: 6, min_revision: 2 }]\n",
        ] {
            std::fs::write(
                dir.path().join("bundle.yaml"),
                format!(
                    "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/v3-demo, version: 1.0.0, publisher: acme }}\nruntime:\n  kind: native\n  abi_version: 3\n  library: libfixture.so\n{declarations}"
                ),
            )
            .unwrap();
            let error = super::super::verify_directory(
                dir.path(),
                hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
                super::super::Scope::User,
                false,
                false,
                false,
            )
            .await
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("interface requirements differ from bundle.yaml"),
                "{error:#}"
            );
        }
    }
}
