//! Process-provider discovery, account persistence and OAuth through the app.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::{
    auth::AuthCredential,
    config::{ConfigEditError, SavedProviderKey, provider_checks},
    provider_registry::ProviderKinds,
};
use crate::app::installed_bundle_refresh::ActiveBundles;
use crate::app::provider_loader::load_from_active;
use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};
use crate::provider::OAuthError;
use crate::provider::{OAuthLoginRequest, ReqwestOAuthHttpClient};
use std::{path::Path, sync::Arc, time::Duration};

// Start each mock in a private test process. Parallel native-loader
// fixtures and provider startup must not depend on one another's lifetime.
/// Loads two mock process providers: `cli-proc` declares
/// `endpoint: none`, `http-proc` declares nothing.
async fn endpoint_kinds() -> Arc<ProviderKinds> {
    const MOCK_JS: &str = r#"
function reply(id, result) {
  process.stdout.write(JSON.stringify({jsonrpc: "2.0", id, result}) + "\n");
}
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
    if (msg.method === "initialize") {
      const base = {aliases: [], description: "mock", min_output_tokens: 1};
      reply(msg.id, {
        protocol_version: 1,
        plugin: {id: "mock-endpoint", version: "0.1.0", kind: "bun"},
        tools: [], hooks: [],
        providers: [
          {...base, kind: "cli-proc", endpoint: "none", supports_subscription_auth: true},
          {...base, kind: "http-proc"},
        ],
      });
    } else if (msg.method === "shutdown") {
      reply(msg.id, {});
      process.stdout.end(() => process.exit(0));
    }
  }
});
"#;
    let prepared = prepare_package(BundleSource::new(
        "mock-endpoint",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity:
  id: test/provider-endpoint
  version: 0.1.0
  publisher: test
namespace: mock-endpoint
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
            SourceFile::new("dist/main.js", MOCK_JS.as_bytes()),
        ],
    ))
    .unwrap();
    let active = ActiveBundles {
        installed: vec![prepared],
        ..Default::default()
    };
    load_from_active(&active).await.unwrap()
}

#[tokio::test]
async fn a_provider_whose_kind_declares_no_endpoint_needs_no_base_url() -> anyhow::Result<()> {
    let Some(_home) = crate::app::test_env::isolated_home(
        a_provider_whose_kind_declares_no_endpoint_needs_no_base_url,
    )?
    else {
        return Ok(());
    };
    let kinds = endpoint_kinds().await;
    provider_checks::assert_endpoint_policy(&kinds)
}

#[tokio::test]
async fn removing_the_endpoint_preserves_models_that_override_the_protocol() -> anyhow::Result<()> {
    let Some(_home) = crate::app::test_env::isolated_home(
        removing_the_endpoint_preserves_models_that_override_the_protocol,
    )?
    else {
        return Ok(());
    };
    use crate::app::provider_control::persist_provider_upsert;
    let kinds = endpoint_kinds().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let models = dir.path().join("models.toml");
    let before = "schema_version = 1\n[providers.agy]\nkind = 'cli-proc'\nbase_url = 'https://models.example'\nmodels = [{id = 'web', kind = 'openai'}]\n";
    std::fs::write(&cfg, "schema_version = 3\n").unwrap();
    std::fs::write(&models, before).unwrap();
    let result = persist_provider_upsert(
        &cfg,
        "agy",
        "cli-proc",
        "",
        SavedProviderKey::Keep,
        None,
        None,
        &kinds,
    )
    .await;
    assert_eq!(std::fs::read_to_string(&models).unwrap(), before);
    assert!(matches!(result, Err(ConfigEditError::Invalid(e)) if e.contains("requires base_url")));
    Ok(())
}

async fn mock_oauth_kinds(redirect_file: &Path) -> Arc<ProviderKinds> {
    let server_js = r#"
const fs = require("fs");
const REDIRECT_FILE = __REDIRECT_FILE__;
function reply(id, result = null, error = null) {
  const frame = {jsonrpc: "2.0", id};
  if (error !== null) frame.error = error; else frame.result = result;
  process.stdout.write(JSON.stringify(frame) + "\n");
}
function check(cond, what) { if (!cond) throw new Error("mock assertion failed: " + what); }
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
    const rid = msg.id, method = msg.method, params = msg.params || {};
    if (method === "initialize") {
      reply(rid, {
        protocol_version: 1,
        plugin: {id: "mock-oauth-prov", version: "0.1.0", kind: "bun"},
        hooks: [], tools: [],
        providers: [{
          kind: "mock-oauth-anthropic", aliases: [],
          description: "Mock OAuth process provider",
          min_output_tokens: 1, prompt_cache: true, tool_images: true,
          reasoning_replay: "none", reasoning_variant_labels: [],
          supports_subscription_auth: true,
          oauth: {
            oauth_type: "mock-claude-plan",
            default_base_url: "https://api.anthropic.com/v1",
            default_model: "claude-sonnet-4-6",
            supports_loopback: true, supports_manual_code: true,
            supports_revoke: false, loopback_path: "/callback",
            authorize_origins: ["https://claude.ai"],
          },
        }, {
          kind: "mock-revocable",
          description: "Mock revocable OAuth process provider",
          oauth: {
            oauth_type: "mock-revocable",
            default_base_url: "https://api.anthropic.com/v1",
            default_model: "claude-sonnet-4-6",
            supports_manual_code: true, supports_revoke: true,
            authorize_origins: ["https://claude.ai"],
          },
        }],
      });
    } else if (method === "provider/oauth_start") {
      check(params.oauth_type === "mock-claude-plan", "oauth_type");
      if (params.loopback) {
        fs.writeFileSync(REDIRECT_FILE, params.redirect_uri + "\nstate-xyz\n");
      } else {
        check(!("redirect_uri" in params), "redirect_uri absent");
      }
      reply(rid, {
        flow_id: "flow-1",
        authorize_url: "https://claude.ai/oauth/authorize?state=state-xyz",
        state: "state-xyz",
        loopback: params.loopback,
      });
    } else if (method === "provider/oauth_exchange") {
      check(params.flow_id === "flow-1", "flow_id");
      check(params.code === "cb-code-99", "code");
      check(params.state === "state-xyz", "state");
      reply(rid, {credential: {
        oauth_type: "mock-claude-plan", client_id: "cid-1",
        access_token: "sk-ant-oat01-initial",
        refresh_token: "sk-ant-ort01-initial",
        expires_at: "2000-01-01T00:00:00Z", account_id: "acct-42",
      }});
    } else if (method === "provider/oauth_refresh") {
      if (params.refresh_token === "sk-ant-ort01-revoked") {
        reply(rid, {error: {kind: "needs_login", message: "invalid_grant"}});
      } else if (params.refresh_token === "temporary-outage") {
        reply(rid, {error: {kind: "network", message: "token endpoint unavailable"}});
      } else {
        check(params.refresh_token === "sk-ant-ort01-initial" || params.refresh_token === "malformed-expiry", "refresh_token");
        reply(rid, {credential: {
          oauth_type: "mock-claude-plan", client_id: "cid-1",
          access_token: "sk-ant-oat01-refreshed",
          refresh_token: "sk-ant-ort01-rotated",
          expires_at: params.refresh_token === "malformed-expiry" ? "tomorrow" : "2099-01-02T00:00:00Z",
        }});
      }
    } else if (method === "provider/oauth_revoke") {
      check(params.oauth_type === "mock-revocable", "oauth_type");
      if (params.refresh_token === "fail") {
        reply(rid, {ok: false, error: {kind: "network"}});
      } else {
        check(params.refresh_token === "success", "refresh_token");
        reply(rid, {ok: true});
      }
    } else if (method === "provider/models") {
      const cred = params.credential || {};
      check(cred.token === "sk-ant-oat01-refreshed", "cred token");
      check(cred.oauth_type === "mock-claude-plan", "cred oauth_type");
      check(cred.account_id === "acct-42", "cred account_id");
      if (params.provider_id === "catalog-relay") {
        check(params.base_url === "https://relay.invalid/v1", "base_url");
        const headers = params.headers;
        check(Object.keys(headers).length === 2, "headers len");
        const lowered = {};
        for (const [name, value] of Object.entries(headers)) lowered[name.toLowerCase()] = value;
        check(lowered["x-tenant"] === "account" && lowered["x-provider"] === "keep", "headers");
      }
      reply(rid, {auth: "credentialed", models: [{id: "claude-sonnet-4-6"}], error: null});
    } else if (method === "shutdown") {
      reply(rid, {});
      process.stdout.end(() => process.exit(0));
    }
  }
});
"#
    .replace(
        "__REDIRECT_FILE__",
        &format!("{:?}", redirect_file.display().to_string()),
    );

    let prepared = prepare_package(BundleSource::new(
        "mock-oauth-prov",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity:
  id: test/mock-oauth-anthropic
  version: 0.1.0
  publisher: test
namespace: mock-oauth-prov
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
            SourceFile::new("dist/main.js", server_js.as_bytes()),
        ],
    ))
    .unwrap();
    let active = ActiveBundles {
        installed: vec![prepared],
        ..Default::default()
    };
    load_from_active(&active).await.unwrap()
}

#[tokio::test]
async fn manual_oauth_login_times_out_and_runtime_exits_with_stdin_open() {
    const CHILD: &str = "HYA_TEST_IDLE_OAUTH_STDIN";
    if std::env::var_os(CHILD).is_none() {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let _open_stdin = child.stdin.take().unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("login runtime did not shut down while stdin was open")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("Paste code#state or the full callback URL"));
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let kinds = mock_oauth_kinds(&tmp.path().join("redirect.txt")).await;
    let flow = kinds.auth_flow("mock-claude-plan").unwrap();
    let err = flow
        .login(
            OAuthLoginRequest {
                client_id: None,
                login_hint: None,
                id_token_hint: None,
                loopback: false,
                browser: Some(false),
                timeout: Duration::from_millis(40),
                interaction: std::sync::Arc::new(crate::provider::login::TerminalLoginInteraction),
            },
            Arc::new(ReqwestOAuthHttpClient::new().unwrap()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OAuthError::Timeout(_)));
}

#[tokio::test]
async fn process_oauth_discovery_refreshes_expired_login_before_model_rpc() {
    let tmp = tempfile::tempdir().unwrap();
    let redirect_file = tmp.path().join("redirect.txt");
    let kinds = mock_oauth_kinds(&redirect_file).await;
    let (store, cred) =
        provider_checks::assert_discovery_and_refresh(tmp.path(), redirect_file, &kinds).await;
    for (oauth_type, token, expected_warning) in [
        ("unavailable", "unused", Some("flow was unavailable")),
        ("mock-claude-plan", "unused", None),
        (
            "mock-revocable",
            "fail",
            Some("revocation was not confirmed"),
        ),
        ("mock-revocable", "success", None),
        ("chatgpt-plan", "unused", Some("ChatGPT Settings")),
    ] {
        let mut credential = cred.clone();
        credential.oauth_type = oauth_type.into();
        credential.refresh_token = token.into();
        let id = store
            .save("logout-test", &AuthCredential::OAuth(credential))
            .unwrap();
        let logout = store.begin_logout("logout-test", id).unwrap().unwrap();
        let warning = crate::app::oauth::logout_with_http(logout, false, Some(&kinds), || {
            assert_eq!(oauth_type, "mock-revocable");
            Ok(Arc::new(
                crate::provider::ReqwestOAuthHttpClient::new().unwrap(),
            ))
        })
        .await
        .unwrap();
        match expected_warning {
            Some(expected) => assert!(warning.unwrap().contains(expected)),
            None => assert_eq!(warning, None),
        }
        assert!(matches!(
            store.load("logout-test").unwrap(),
            Some(AuthCredential::SignedOut(_))
        ));
    }
}
