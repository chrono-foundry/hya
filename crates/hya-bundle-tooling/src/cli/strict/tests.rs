#![allow(clippy::unwrap_used)]

#[tokio::test]
async fn verify_strict_validates_descriptors_and_rejects_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("strict-bundle");
    std::fs::create_dir_all(src.join("mcp")).unwrap();
    std::fs::write(
        src.join("bundle.yaml"),
        "kind: Bundle\nschema_version: 2\nidentity: { id: acme/strict-ok, version: 1.0.0, publisher: acme }\nruntime: { kind: static }\nresources:\n  mcp: [{ id: docs, path: mcp/docs.json }]\n",
    )
    .unwrap();
    std::fs::write(
        src.join("mcp/docs.json"),
        r#"{"transport":"http","url":"https://mcp.example.com/v1","headers":{"Authorization":"Bearer ${env:DOCS_TOKEN}"}}"#,
    )
    .unwrap();

    crate::cli::verify::verify(
        &src,
        hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::cli::Scope::User,
        true,
        false,
    )
    .await
    .unwrap();

    // Also verify packed .hyabundle with --strict.
    let pkg = dir.path().join("strict-ok.hyabundle");
    crate::cli::verify::pack(&src, &pkg).unwrap();
    crate::cli::verify::verify(
        &pkg,
        hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::cli::Scope::User,
        true,
        false,
    )
    .await
    .unwrap();

    // Hardcoded Bearer secret in MCP headers must fail --strict.
    std::fs::write(
        src.join("mcp/docs.json"),
        r#"{"transport":"http","url":"https://mcp.example.com/v1","headers":{"Authorization":"Bearer supersecretliteralvalue12345678"}}"#,
    )
    .unwrap();
    let err = crate::cli::verify::verify(
        &src,
        hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::cli::Scope::User,
        true,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("hardcoded secret"), "{err}");

    // Unknown placeholder in MCP must fail --strict.
    std::fs::write(
        src.join("mcp/docs.json"),
        r#"{"transport":"http","url":"https://mcp.example.com/${UNKNOWN_VAR}"}"#,
    )
    .unwrap();
    let err = crate::cli::verify::verify(
        &src,
        hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::cli::Scope::User,
        true,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("unsupported placeholder"), "{err}");

    // PEM private key in config.example.yml must fail --strict.
    std::fs::write(
        src.join("mcp/docs.json"),
        r#"{"transport":"http","url":"https://mcp.example.com/v1"}"#,
    )
    .unwrap();
    std::fs::write(
        src.join("config.example.yml"),
        "key: |\n  -----BEGIN PRIVATE KEY-----\n  MIIBVQIBADANBg==\n  -----END PRIVATE KEY-----\n",
    )
    .unwrap();
    let err = crate::cli::verify::verify(
        &src,
        hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::cli::Scope::User,
        true,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("PEM private key"), "{err}");
}
