#![allow(clippy::unwrap_used)]

#[test]
fn schema_rows_confirmation_prompts_and_scope_helpers() {
    assert_eq!(
        crate::cli::schema::format_schema_rows(&[]),
        "SCHEME TOOL WRITABLE\n"
    );
    assert_eq!(
        crate::cli::schema::format_schema_rows(&[hya_bundle::PreparedSchema {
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
            crate::cli::Scope::from(crate::cli::WriteScope::default()),
            crate::cli::ReadScope::default().filter()
        ),
        (crate::cli::Scope::User, None)
    );
    assert_eq!(
        crate::cli::Scope::from(crate::cli::WriteScope::Project),
        crate::cli::Scope::Project
    );
    assert_eq!(
        crate::cli::ReadScope::User.filter(),
        Some(crate::cli::ScopeFilter::User)
    );
    assert_eq!(
        crate::cli::ReadScope::Builtin.filter(),
        Some(crate::cli::ScopeFilter::Builtin)
    );
    assert_eq!(
        super::action_label(&hya_app::bundle_registry::BundleInstallAction::Replace {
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
    let package_bytes = crate::write_public_package(&source).unwrap();
    let (prepared, files) = hya_bundle::read_public_package(&package_bytes).unwrap();
    let inspection = crate::PublicPackageInspection {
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
    assert!(matches!(accepted, crate::admin::SelfCheck::Passed(_)));
    assert!(
        marker.is_file(),
        "confirming install must execute declared self-check"
    );
}
