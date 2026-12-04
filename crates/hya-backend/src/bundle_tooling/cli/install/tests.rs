#![allow(clippy::unwrap_used)]

#[test]
fn schema_rows_confirmation_prompts_and_scope_helpers() {
    assert_eq!(
        crate::bundle_tooling::cli::schema::format_schema_rows(&[]),
        "SCHEME TOOL WRITABLE\n"
    );
    assert_eq!(
        crate::bundle_tooling::cli::schema::format_schema_rows(&[hya_bundle::PreparedSchema {
            scheme: "db".into(),
            tool: "query".into(),
            writable: false,
        }]),
        "SCHEME TOOL WRITABLE\ndb query false\n"
    );
    let mut out = Vec::new();
    super::confirm_from(
        "Install x\n",
        "install",
        true,
        std::io::Cursor::new(""),
        &mut out,
    )
    .unwrap();
    assert!(out.is_empty());
    super::confirm_from(
        "Install x\n",
        "install",
        false,
        std::io::Cursor::new("YES\n"),
        &mut out,
    )
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("[y/N]"));
    for input in ["n\n", ""] {
        let err = super::confirm_from(
            "Remove x\n",
            "remove",
            false,
            std::io::Cursor::new(input),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("cancelled"), "{input:?}: {err}");
    }
    assert_eq!(
        (
            crate::bundle_tooling::cli::Scope::from(
                crate::bundle_tooling::cli::WriteScope::default()
            ),
            crate::bundle_tooling::cli::ReadScope::default().filter()
        ),
        (crate::bundle_tooling::cli::Scope::User, None)
    );
    assert_eq!(
        crate::bundle_tooling::cli::Scope::from(crate::bundle_tooling::cli::WriteScope::Project),
        crate::bundle_tooling::cli::Scope::Project
    );
    assert_eq!(
        crate::bundle_tooling::cli::ReadScope::User.filter(),
        Some(crate::bundle_tooling::cli::ScopeFilter::User)
    );
    assert_eq!(
        crate::bundle_tooling::cli::ReadScope::Builtin.filter(),
        Some(crate::bundle_tooling::cli::ScopeFilter::Builtin)
    );
    assert_eq!(
        super::action_label(&crate::app::bundle_registry::BundleInstallAction::Replace {
            installed_version: "1.0.0".into()
        }),
        "replace from=1.0.0"
    );
}

#[tokio::test]
async fn declining_install_confirmation_never_executes_package_self_check() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("check-ran.marker");
    let source = hya_bundle::BundleSource::new(
        "check-probe",
        vec![hya_bundle::SourceFile::new(
            "bundle.yaml",
            format!(
                "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/check-probe\n  version: 1.0.0\n  publisher: acme\ncheck:\n  command: [sh, -c, \"echo ran > '{}'\"]\n  timeout_secs: 10\n",
                marker.display()
            )
            .into_bytes(),
        )],
    );
    let package_bytes = crate::bundle_tooling::write_public_package(&source).unwrap();
    let (prepared, files) = hya_bundle::read_public_package(&package_bytes).unwrap();
    let inspection = crate::bundle_tooling::PublicPackageInspection {
        prepared,
        files,
        source_digest: [0_u8; 32],
    };

    // Declining without `-y` MUST abort BEFORE executing `check.command`.
    let mut prompt_out = Vec::new();
    let declined = super::confirm_and_run_self_check(
        &inspection,
        "Install acme/check-probe 1.0.0\n  check: sh -c ...\n",
        false,
        std::io::Cursor::new("n\n"),
        &mut prompt_out,
    )
    .await;
    assert!(
        declined.is_err(),
        "declining confirmation must cancel install"
    );
    assert!(
        !marker.exists(),
        "declining install confirmation must NEVER execute package check.command"
    );

    // Accepting confirmation executes `check.command` and creates the marker.
    let mut prompt_out = Vec::new();
    let accepted = super::confirm_and_run_self_check(
        &inspection,
        "Install acme/check-probe 1.0.0\n",
        false,
        std::io::Cursor::new("y\n"),
        &mut prompt_out,
    )
    .await
    .unwrap();
    assert!(matches!(
        accepted,
        crate::bundle_tooling::admin::SelfCheck::Passed(_)
    ));
    assert!(
        marker.is_file(),
        "confirming install must execute declared self-check"
    );
}

mod remote;
mod sigstore_fixture;

#[tokio::test]
async fn sigstore_install_binds_full_plane_to_the_exact_archive() {
    use crate::app::bundle_registry::BundleRegistry;
    use clap::Parser;
    use hya_bundle::TrustTier;
    use hya_bundle::{BundleCatalog, BundleSource, SourceFile};
    use sqlx::Connection as _;

    const CHILD: &str = "HYA_TEST_SIGSTORE_INSTALL_CHILD";
    const ID: &str = "hya/plan";
    const MANIFEST: &str = "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/plan\n  version: 1.0.0\n  publisher: hya\ntool_plane: full\n";

    // Keep the trust root and XDG overrides isolated from the other CLI tests.
    if std::env::var_os(CHILD).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bundle_tooling::cli::install::tests::sigstore_install_binds_full_plane_to_the_exact_archive",
                "--nocapture",
            ])
            .current_dir(temp.path())
            .env(CHILD, "1")
            .env_remove("HYA_HOME")
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("XDG_DATA_HOME", temp.path())
            .env("HYA_SIGSTORE_TRUSTED_ROOT", temp.path().join("root.json"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("test result: ok. 1 passed"), "{stdout}");
        assert!(stdout.contains("trust_tier=official"), "{stdout}");
        assert!(stdout.contains("trust_tier=local"), "{stdout}");
        return;
    }

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: crate::bundle_tooling::cli::BundleCommand,
    }

    async fn run(args: &[&str]) -> anyhow::Result<()> {
        let command = Cli::try_parse_from(args)?.command;
        crate::bundle_tooling::cli::run(command, "sigstore-test.db".into(), &|_| {
            Box::pin(async { None })
        })
        .await
    }

    async fn assert_plane(registry: &BundleRegistry, tier: TrustTier, is_full: bool) {
        let snapshot = registry.snapshot_with_catalogs().await.unwrap();
        let [installed] = snapshot.bundles.as_slice() else {
            panic!("expected one installed bundle");
        };
        assert_eq!(installed.trust_tier, tier);
        let catalog = BundleCatalog::from_verified_catalogs(&[&installed.prepared]).unwrap();
        assert_eq!(catalog.grants_full_tool_plane(ID), is_full);
    }

    let source = |manifest: &str| {
        BundleSource::new(
            "sigstore-test",
            vec![SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec())],
        )
    };
    let archive = crate::bundle_tooling::write_public_package(&source(MANIFEST)).unwrap();
    let (root, signature) = sigstore_fixture::signed_fixture(&archive);
    std::fs::write("root.json", root).unwrap();
    std::fs::write("good.sigstore.json", &signature).unwrap();
    std::fs::write("bad.sigstore.json", "{}").unwrap();
    std::fs::write("test.hyabundle", &archive).unwrap();
    let registry_path = crate::app::bundle_registry_path();

    let error = run(&[
        "bundle",
        "install",
        "-y",
        "test.hyabundle",
        "--sigstore",
        "bad.sigstore.json",
    ])
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("verify Sigstore bundle"));
    assert!(!registry_path.exists());

    let other_source = source(&format!("{MANIFEST}check:\n  command: [\"true\"]\n"));
    let other_archive = crate::bundle_tooling::write_public_package(&other_source).unwrap();
    std::fs::write("other.hyabundle", other_archive).unwrap();
    let error = run(&[
        "bundle",
        "install",
        "-y",
        "other.hyabundle",
        "--sigstore",
        "good.sigstore.json",
    ])
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("verify Sigstore bundle"));
    assert!(!registry_path.exists());

    let error = run(&[
        "bundle",
        "install",
        "--scope",
        "project",
        "-y",
        "test.hyabundle",
        "--sigstore",
        "good.sigstore.json",
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("requires a user-scope"));
    assert!(!std::path::Path::new(".hya").exists());

    run(&["bundle", "install", "-y", "test.hyabundle"])
        .await
        .unwrap();
    let registry_path = registry_path.to_str().unwrap();
    let registry = BundleRegistry::connect(registry_path).await.unwrap();
    let snapshot = registry.snapshot().await.unwrap();
    let row = &snapshot.bundles[0];
    assert_eq!(row.trust_tier, TrustTier::Local);
    assert_eq!(row.archive_sha256, None);
    assert_eq!(row.sigstore_bundle_json, None);
    assert_plane(&registry, TrustTier::Local, false).await;
    let mut sql = sqlx::SqliteConnection::connect(registry_path)
        .await
        .unwrap();
    sqlx::query("UPDATE installed_bundle SET trust_tier = 'official'")
        .execute(&mut sql)
        .await
        .unwrap();
    assert_plane(&registry, TrustTier::Local, false).await;

    run(&[
        "bundle",
        "install",
        "-y",
        "test.hyabundle",
        "--sigstore",
        "good.sigstore.json",
    ])
    .await
    .unwrap();
    run(&["bundle", "info", "--scope", "user", ID])
        .await
        .unwrap();
    let snapshot = registry.snapshot().await.unwrap();
    let row = &snapshot.bundles[0];
    assert_eq!(row.trust_tier, TrustTier::Official);
    assert_eq!(row.archive_sha256, Some(row.source_digest));
    assert_eq!(
        row.sigstore_bundle_json.as_deref(),
        Some(signature.as_str())
    );
    assert_plane(&registry, TrustTier::Official, true).await;

    // A valid official proof copied alongside a different prepared payload
    // cannot grant that payload the full plane.
    let other = crate::bundle_tooling::prepare_package(other_source).unwrap();
    sqlx::query("UPDATE installed_bundle SET prepared_digest = ?, prepared_bytes = ?")
        .bind(other.digest())
        .bind(other.bytes())
        .execute(&mut sql)
        .await
        .unwrap();
    assert_plane(&registry, TrustTier::Local, false).await;
    run(&["bundle", "info", "--scope", "user", ID])
        .await
        .unwrap();
}
