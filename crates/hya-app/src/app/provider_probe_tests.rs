use super::host_runtime::AppHostRuntime;
use crate::engine::CategoryRegistry;
use crate::tool::host_runtime::ports::ProviderAccounts as _;
use hya_domain::domain::OwnerRunId;
use hya_store::store::SessionStore;
use std::sync::Arc;

#[tokio::test]
async fn probe_account_process_provider_transport_error_with_auth_required_is_not_http_401() {
    use crate::app::auth::{
        AuthCredential, JsonFileCredentialStore, SaveAccountMode, SaveAccountOptions,
    };
    use crate::app::installed_bundle_refresh::ActiveBundles;
    use crate::app::provider_loader::load_from_active;
    use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};
    use std::collections::BTreeMap;

    const PROBE_MOCK_JS: &str = r#"
function send(obj) { process.stdout.write(JSON.stringify(obj) + "\n"); }
function reply(id, result) { send({jsonrpc: "2.0", id, result}); }
let buf = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buf += chunk;
  let i;
  while ((i = buf.indexOf("\n")) >= 0) {
    const line = buf.slice(0, i).trim();
    buf = buf.slice(i + 1);
    if (!line) continue;
    const msg = JSON.parse(line);
    const method = msg.method, mid = msg.id, params = msg.params || {};
    if (method === "initialize") {
      reply(mid, {
        protocol_version: 1,
        plugin: {id: "mock-probe-prov", version: "0.1.0", kind: "bun"},
        tools: [], hooks: [],
        providers: [{
          kind: "mock-probe-proc", endpoint: "none", aliases: [],
          description: "Mock probe error provider",
          prompt_cache: false, tool_images: false, min_output_tokens: 1,
          reasoning_replay: "none", reasoning_variant_labels: [],
          supports_subscription_auth: true,
        }],
      });
    } else if (method === "shutdown") {
      reply(mid, {});
      process.stdout.end(() => process.exit(0));
    } else if (method === "provider/models") {
      const mode = (params.headers || {})["x-test-mode"] || "";
      if (mode === "transport") {
        reply(mid, {auth: "auth_required", models: [],
          error: {kind: "transport", message: "claude executable not found"}});
      } else if (mode === "timeout") {
        reply(mid, {auth: "auth_required", models: [],
          error: {kind: "timeout", message: "probe timed out"}});
      } else if (mode === "http_403") {
        reply(mid, {auth: "auth_rejected", models: [],
          error: {kind: "http_status", status: 403, message: "forbidden"}});
      } else if (mode === "auth_required_only") {
        reply(mid, {auth: "auth_required", models: []});
      } else {
        reply(mid, {auth: "credentialed", models: [{id: "claude-ok"}]});
      }
    }
  }
});
"#;

    let prepared = prepare_package(BundleSource::new(
        "mock-probe-prov",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity:
  id: test/provider-probe-err
  version: 0.1.0
  publisher: test
namespace: mock-probe-prov
runtime:
  kind: js
  mode: process
  command: [bun, '${BUNDLE_ROOT}/dist/main.js']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.js }
"#
                .as_bytes(),
            ),
            SourceFile::new("dist/main.js", PROBE_MOCK_JS.as_bytes()),
        ],
    ))
    .unwrap();
    let active = ActiveBundles {
        installed: vec![prepared],
        ..Default::default()
    };
    let kinds = load_from_active(&active).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let models_path = dir.path().join("models.toml");
    std::fs::write(
            &models_path,
            "schema_version = 1\n[providers.anthropic-proc]\nkind = \"mock-probe-proc\"\nbase_url = \"https://api.anthropic.com/v1\"\n",
        )
        .unwrap();
    let cred_store = JsonFileCredentialStore::new(auth_path.clone());
    for (label, mode) in [
        ("transport", "transport"),
        ("timeout", "timeout"),
        ("forbidden", "http_403"),
        ("unauth", "auth_required_only"),
        ("healthy", "ok"),
    ] {
        cred_store
            .save_account(
                "anthropic-proc",
                &AuthCredential::Api {
                    token: format!("sk-ant-{label}"),
                },
                SaveAccountOptions {
                    mode: SaveAccountMode::InsertNew,
                    label: Some(label.into()),
                    base_url: None,
                    headers: BTreeMap::from([("x-test-mode".into(), mode.into())]),
                },
            )
            .unwrap();
    }

    let store = SessionStore::connect_memory().await.unwrap();
    let agent = crate::fixtures::agent("build", "fake", dir.path().to_path_buf());
    let host = AppHostRuntime::new(
        store,
        OwnerRunId::new(),
        dir.path().join("config.toml"),
        #[cfg(all(unix, feature = "native-v3"))]
        Default::default(),
        agent,
        Arc::new(CategoryRegistry::default()),
    )
    .with_account_files(auth_path, models_path.clone());
    host.attach_provider_kinds(Arc::new(arc_swap::ArcSwap::from(kinds)));

    // Transport failure alongside auth_required MUST NOT report HTTP 401.
    let transport = host
        .probe_provider_account("anthropic-proc", "transport")
        .await
        .unwrap();
    assert!(!transport.ok);
    assert_eq!(transport.http_status, None);
    assert_eq!(transport.error.as_deref(), Some("transport error"));

    // Timeout alongside auth_required MUST NOT report HTTP 401.
    let timed_out = host
        .probe_provider_account("anthropic-proc", "timeout")
        .await
        .unwrap();
    assert!(!timed_out.ok);
    assert_eq!(timed_out.http_status, None);
    assert_eq!(timed_out.error.as_deref(), Some("probe timed out"));

    // HTTP 403 alongside auth_rejected MUST preserve exact HTTP 403 status.
    let forbidden = host
        .probe_provider_account("anthropic-proc", "forbidden")
        .await
        .unwrap();
    assert!(!forbidden.ok);
    assert_eq!(forbidden.http_status, Some(403));
    assert_eq!(forbidden.error.as_deref(), Some("HTTP 403"));

    // Pure auth_required with no overriding local error still maps to HTTP 401.
    let unauth = host
        .probe_provider_account("anthropic-proc", "unauth")
        .await
        .unwrap();
    assert!(!unauth.ok);
    assert_eq!(unauth.http_status, Some(401));
    assert_eq!(unauth.error.as_deref(), Some("authentication required"));

    // A process provider that needs no endpoint still probes its account.
    std::fs::write(
        &models_path,
        "schema_version = 1\n[providers.anthropic-proc]\nkind = 'mock-probe-proc'\n",
    )
    .unwrap();
    let healthy = host
        .probe_provider_account("anthropic-proc", "healthy")
        .await
        .unwrap();
    assert!(healthy.ok);
    assert_eq!(healthy.http_status, Some(200));
    assert_eq!(healthy.error, None);
}
