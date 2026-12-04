#![allow(clippy::unwrap_used)]

#[tokio::test]
async fn verify_protocol_smoke_checks_initialize_declarations_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("smoke-bundle");
    std::fs::create_dir_all(src.join("tools")).unwrap();
    std::fs::create_dir_all(src.join("hooks")).unwrap();
    std::fs::create_dir_all(src.join("schemas")).unwrap();
    std::fs::write(
        src.join("bundle.yaml"),
        r#"kind: Bundle
schema_version: 2
identity: { id: acme/smoke, version: 1.0.0, publisher: acme }
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/plugin.py']
resources:
  tools:
    - { id: ping, path: tools/ping.json }
  hooks:
    - { id: session.start, path: hooks/hooks.json }
apis:
  - { id: health, method: GET, scope: global, path: /health, response_schema: schemas/health.json }
assets:
  - { id: plugin, path: plugin.py }
  - { id: health-schema, path: schemas/health.json }
"#,
    )
    .unwrap();
    std::fs::write(
        src.join("tools/ping.json"),
        r#"{"schema_version":1,"name":"ping","description":"Ping tool.","permission":"read_only","parameters":{"type":"object"}}"#,
    )
    .unwrap();
    std::fs::write(
        src.join("hooks/hooks.json"),
        r#"{"schema_version":1,"hooks":[{"event":"session.start","handler":{"kind":"rpc","method":"hook/session.start"}}]}"#,
    )
    .unwrap();
    std::fs::write(src.join("schemas/health.json"), r#"{"type":"object"}"#).unwrap();
    let matching_plugin = r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocol_version": 1,
                "plugin": {"id": "smoke", "version": "1.0.0", "kind": "bun"},
                "tools": [{"name": "ping", "description": "Ping tool.", "inputSchema": {"type": "object"}}],
                "hooks": [{"name": "session.start"}],
                "apis": [{"name": "health"}]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif m == "shutdown":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}) + "\n")
        sys.stdout.flush()
        sys.exit(0)
"#;
    std::fs::write(src.join("plugin.py"), matching_plugin).unwrap();

    // Directory source verify with --strict --protocol-smoke succeeds.
    crate::bundle_tooling::cli::verify::verify(
        &src,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        true,
        false,
    )
    .await
    .unwrap();

    // Packed .hyabundle verify with --strict --protocol-smoke also succeeds.
    let pkg = dir.path().join("smoke.hyabundle");
    crate::bundle_tooling::cli::verify::pack(&src, &pkg).unwrap();
    crate::bundle_tooling::cli::verify::verify(
        &pkg,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        true,
        true,
        false,
    )
    .await
    .unwrap();

    // Mismatched tool declaration must fail --protocol-smoke.
    let mismatch_plugin = matching_plugin.replace(r#""name": "ping""#, r#""name": "pong""#);
    std::fs::write(src.join("plugin.py"), mismatch_plugin).unwrap();
    let err = crate::bundle_tooling::cli::verify::verify(
        &src,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        crate::bundle_tooling::cli::WriteScope::User,
        false,
        true,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("tools mismatch"), "{err}");
}
