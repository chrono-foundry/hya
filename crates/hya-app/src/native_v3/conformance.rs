#![allow(clippy::unwrap_used)]

use hya_bundle::{BundleSource, PreparedCatalog, SourceFile};

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../hya-tool-loader/tests/fixtures/build_v3.rs"
));

pub(crate) fn prepare() -> PreparedCatalog {
    let temp = tempfile::tempdir().unwrap();
    hya_bundle_prepare::prepare_package(BundleSource::new(
        "extension-conformance",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 13, min_revision: 2 }
    - { interface_id: 10, min_revision: 1 }
    - { interface_id: 6, min_revision: 1 }
  library: libfixture.so
  capabilities: [services, drivers, schemas, apis, tools]
cli:
  - { name: fixture-busy, api: busy, database: false }
default_agent: build
agents:
  - path: agents/build.md
  - path: agents/worker.md
resources:
  tools: [{ id: v3_probe, path: tools/probe.json }]
"#,
            ),
            SourceFile::new("libfixture.so", compile_v3_fixture(temp.path(), 17)),
            SourceFile::new(
                "agents/build.md",
                "---\nid: build\nrole: main\ncan_spawn: [worker]\n---\nTool conformance.\n",
            ),
            SourceFile::new(
                "agents/worker.md",
                "---\nid: worker\nrole: subagent\n---\nWorker.\n",
            ),
            SourceFile::new(
                "tools/probe.json",
                r#"{
          "name": "v3_probe",
          "description": "Exercise a v3 tool context",
          "permission": "tool",
          "effects": {"effect_class": "workspace_write", "write_set": ["/path"]},
          "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
        }"#,
            ),
        ],
    ))
    .unwrap()
}

pub(crate) fn prepare_tool_batch() -> PreparedCatalog {
    let temp = tempfile::tempdir().unwrap();
    hya_bundle_prepare::prepare_package(BundleSource::new(
        "tool-batch-conformance",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 13, min_revision: 2 }
  library: libfixture.so
  capabilities: [tools]
default_agent: build
agents: [{ path: agents/build.md }]
resources:
  tools: [{ id: v3_probe, path: tools/probe.json }]
"#,
            ),
            SourceFile::new("libfixture.so", compile_v3_fixture(temp.path(), 18)),
            SourceFile::new(
                "agents/build.md",
                "---\nid: build\nrole: main\n---\nTool batch fixture.\n",
            ),
            SourceFile::new(
                "tools/probe.json",
                r#"{
  "name": "v3_probe",
  "description": "Exercise the native tool batch",
  "permission": "read_only",
  "parameters": {"type": "object"}
}"#,
            ),
        ],
    ))
    .unwrap()
}
