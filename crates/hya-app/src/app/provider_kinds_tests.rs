#![allow(clippy::unwrap_used, clippy::expect_used)]
use crate::app::{installed_bundle_refresh::ActiveBundles, provider_loader::load_from_active};
use crate::bundle::{BundleSource, PreparedCatalog, SourceFile, prepare::prepare_package};

const GOOD_JS: &str = r#"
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
      reply(msg.id, {protocol_version: 1,
        plugin: {id: "good-prov", version: "0.1.0", kind: "bun"},
        hooks: [], tools: [],
        providers: [{kind: "good-kind", aliases: [], description: "good",
          min_output_tokens: 1, prompt_cache: false, tool_images: false,
          reasoning_replay: "none", reasoning_variant_labels: [],
          supports_subscription_auth: false}]});
    } else if (msg.method === "shutdown") {
      reply(msg.id, {});
      process.stdout.end(() => process.exit(0));
    }
  }
});
"#;
const CRASH_JS: &str = "console.error('boom');\nprocess.exit(3);\n";

fn process_bundle(name: &str, js: &str) -> PreparedCatalog {
    let yaml = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: test/{name}\n  version: 0.1.0\n  publisher: test\nnamespace: {name}\nruntime:\n  kind: js\n  mode: process\n  command: [bun, '${{BUNDLE_ROOT}}/dist/main.js']\n  capabilities: [providers]\nassets:\n  - {{ id: main, path: dist/main.js }}\n"
    );
    prepare_package(BundleSource::new(
        name,
        vec![
            SourceFile::new("bundle.yaml", yaml.as_bytes()),
            SourceFile::new("dist/main.js", js.as_bytes()),
        ],
    ))
    .unwrap()
}

#[tokio::test]
async fn failing_provider_bundle_is_skipped_and_marked_unavailable() {
    let active = ActiveBundles {
        installed: vec![
            process_bundle("good-prov", GOOD_JS),
            process_bundle("bad-prov", CRASH_JS),
        ],
        ..Default::default()
    };
    let kinds = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        load_from_active(&active),
    )
    .await
    .expect("provider kind load timed out")
    .unwrap();
    assert!(kinds.protocol("good-kind").is_some());
    assert!(kinds.protocol("openai-compatible").is_some());
    let unavailable: Vec<_> = kinds.unavailable().map(|(id, _)| id).collect();
    assert_eq!(unavailable, ["test/bad-prov"]);
}
