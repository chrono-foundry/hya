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

    crate::bundle_tooling::cli::verify::verify(
        &src,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        false,
        false,
    )
    .await
    .unwrap();

    // Also verify packed .hyabundle with --strict.
    let pkg = dir.path().join("strict-ok.hyabundle");
    crate::bundle_tooling::cli::verify::pack(&src, &pkg).unwrap();
    crate::bundle_tooling::cli::verify::verify(
        &pkg,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        false,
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
    let err = crate::bundle_tooling::cli::verify::verify(
        &src,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        false,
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
    let err = crate::bundle_tooling::cli::verify::verify(
        &src,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        false,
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
    let err = crate::bundle_tooling::cli::verify::verify(
        &src,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        false,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("PEM private key"), "{err}");
}

#[tokio::test]
async fn strict_verify_scans_either_manifest_for_secrets_in_source_and_package() {
    let token = format!("ghp_{}", "x".repeat(24));
    let front = format!(
        "# deploy token: {token}\nkind: Bundle\nschema_version: 2\nidentity: {{ id: acme/manifest-secret, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: static }}\n"
    );
    for (name, manifest) in [
        ("bundle.hya.md", format!("---\n{front}---\n")),
        ("bundle.yaml", front.clone()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join(name), manifest).unwrap();
        let pkg = dir.path().join("manifest-secret.hyabundle");
        crate::bundle_tooling::cli::verify::pack(&src, &pkg).unwrap();
        for target in [&src, &pkg] {
            let err = crate::bundle_tooling::cli::verify::verify(
                target,
                crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
                crate::bundle_tooling::cli::WriteScope::User,
                true,
                false,
                false,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(&format!("potential secret in `{name}`")),
                "{}: {err}",
                target.display()
            );
        }
    }
}

#[tokio::test]
async fn strict_verify_rejects_empty_descriptor_in_markdown_manifest() {
    // Manifests a `schema_version: 2` line scan misses: Markdown front matter
    // and YAML flow style.
    let body = "kind: Bundle, schema_version: 2, identity: { id: acme/empty-tool, version: 1.0.0, publisher: acme }, runtime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }, assets: [{ id: runtime, path: runtime.py }], resources: { tools: [{ id: echo, path: tools/echo.json }] }";
    for (name, manifest) in [
        ("bundle.hya.md", format!("---\n{{{body}}}\n---\n")),
        ("bundle.yaml", format!("{{{body}}}\n")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tools")).unwrap();
        std::fs::write(dir.path().join(name), manifest).unwrap();
        std::fs::write(dir.path().join("runtime.py"), "print('fixture')\n").unwrap();
        std::fs::write(dir.path().join("tools/echo.json"), "{}").unwrap();
        let verify = |strict| {
            crate::bundle_tooling::cli::verify::verify(
                dir.path(),
                crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
                crate::bundle_tooling::cli::WriteScope::User,
                strict,
                false,
                false,
            )
        };

        verify(false).await.unwrap();
        let err = verify(true).await.unwrap_err().to_string();
        assert!(
            err.contains("tool descriptor `tools/echo.json` must not be an empty `{}` placeholder"),
            "{name}: {err}"
        );
    }
}
