#![allow(clippy::unwrap_used)]

fn listing(
    id: &str,
    scope: &str,
    state: &str,
    enabled: bool,
    agents: &[&str],
    skills: &[&str],
) -> super::SearchEntry {
    use hya_server::{BundleListing, BundleListingComponents};
    let to_vec = |xs: &[&str]| xs.iter().map(|s| (*s).into()).collect();
    super::search_entry(BundleListing {
        id: id.into(),
        version: "1.0.0".into(),
        kind: "Bundle".into(),
        scope: scope.into(),
        state: state.into(),
        enabled,
        removable: true,
        components: BundleListingComponents {
            agents: to_vec(agents),
            skills: to_vec(skills),
            ..BundleListingComponents::default()
        },
        ..BundleListing::default()
    })
}

#[test]
fn info_file_formats_declarations_and_rejects_bad_suffix_and_private_format() {
    let dir = std::env::temp_dir().join(format!("hya-bundle-info-{}", hya_proto::SessionId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = hya_bundle::BundleSource::new(
        "decl-demo",
        vec![
            hya_bundle::SourceFile::new(
                "bundle.yaml",
                br#"schema_version: 2
kind: Bundle
identity: { id: hya/decl-demo, version: 1.0.0, publisher: hya }
schemas: [{ scheme: db, tool: query, writable: false }]
apis:
  - { id: usage, method: GET, scope: session, path: /usage, description: Token usage }
  - { id: put-item, method: PUT, scope: global, path: "/items/{id}", request_schema: schemas/item.json, response_schema: schemas/item.json }
permission_modes:
  - { id: careful, title: Careful, description: Approves read-only commands }
  - { id: ci, title: CI }
resources:
  tools: [{ id: query, path: extensions/runtime.js }]
  mcp: [{ id: vecdb, path: mcp/vecdb.json }]
  hooks: [{ id: permission.approve, path: hooks/permission-approve.json }]
runtime: { kind: js, mode: process, entry: extensions/runtime.js, command: [bun, run, extensions/runtime.ts] }
assets:
  - { id: item-schema, path: schemas/item.json }
agents: [{ id: decl-lead, role: main, resource_view: { allow: [query, runtime] } }]
"#,
            ),
            hya_bundle::SourceFile::new("extensions/runtime.js", b"export default {}".to_vec()),
            hya_bundle::SourceFile::new("schemas/item.json", br#"{"type":"object"}"#.to_vec()),
            hya_bundle::SourceFile::new("hooks/permission-approve.json", b"{}".to_vec()),
            hya_bundle::SourceFile::new("mcp/vecdb.json", br#"{"command":["python3","vecdb.py"]}"#.to_vec()),
        ],
    );
    let pkg = dir.join("decl-demo.hyabundle");
    let bytes = crate::write_public_package(&source).unwrap();
    std::fs::write(&pkg, &bytes).unwrap();

    let info = super::format_info_file(&pkg).unwrap();
    for expected in [
        "format: public-v1",
        "name: hya/decl-demo",
        "origin: package",
        "state: inspected",
        "schema: db tool=query writable=false",
        "process: bun command=bun run extensions/runtime.ts",
        "mcp: bundle:hya/decl-demo/mcp/vecdb",
        "api: PUT global /items/{id} id=put-item request_schema=schemas/item.json response_schema=schemas/item.json",
        "api: GET session /usage id=usage description=Token usage",
        "permission_mode: hya/decl-demo/careful title=Careful description=Approves read-only commands",
        "permission_mode: hya/decl-demo/ci title=CI",
    ] {
        assert!(
            info.lines().any(|l| l == expected),
            "missing {expected:?}:\n{info}"
        );
    }
    for bad_name in ["demo.HYABUNDLE", "demo.hyabundle.extra"] {
        let bad = dir.join(bad_name);
        std::fs::write(&bad, &bytes).unwrap();
        assert!(
            super::format_info_file(&bad)
                .unwrap_err()
                .to_string()
                .contains("exact lowercase .hyabundle suffix")
        );
    }
    let mut private = b"HYABNDL\0".to_vec();
    for v in [1_u16, 1, 1, 24, 12, 16] {
        private.extend_from_slice(&v.to_le_bytes());
    }
    private.extend_from_slice(&1_u64.to_le_bytes());
    private.extend_from_slice(&[0x6e; 32]);
    private.extend_from_slice(b"x86_64-unknown-linux-gnu");
    private.extend_from_slice(&[0; 29]);
    let priv_path = dir.join("private.hyabundle");
    std::fs::write(&priv_path, private).unwrap();
    assert!(
        super::format_info_file(&priv_path)
            .unwrap_err()
            .to_string()
            .contains("invalid bundle package format")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_entry_formatting_filters_and_falls_back_including_unreadable_rows() {
    let entries = vec![
        listing(
            "hya/goal-loop",
            "first_party",
            "active",
            true,
            &["hya-goal-guide"],
            &["goal-contract"],
        ),
        listing("hya/wf", "user", "active", true, &["demo-worker"], &[]),
        listing("hya/broken-on", "user", "unreadable", true, &["x"], &[]),
        listing(
            "hya/broken-off",
            "project",
            "unreadable",
            false,
            &["x"],
            &[],
        ),
    ];
    let table = super::format_list_rows(entries.iter().map(|e| &e.row));
    for row in [
        "NAME VERSION AGENT STATE KIND SCOPE\n",
        "hya/goal-loop 1.0.0 hya-goal-guide active Bundle builtin\n",
        "hya/wf 1.0.0 demo-worker active Bundle user\n",
        "hya/broken-on 1.0.0 - unreadable (reinstall) - user\n",
        "hya/broken-off 1.0.0 - disabled, unreadable (reinstall) - project\n",
    ] {
        assert!(table.contains(row), "missing {row:?}:\n{table}");
    }
    let (matched, fallback) = super::filter_search_entries(&entries, "GOAL-CONTRACT").unwrap();
    assert!(!fallback && matched.len() == 1 && matched[0].name == "hya/goal-loop");
    let (all, fallback) = super::filter_search_entries(&entries, "schemas").unwrap();
    assert!(fallback && all.len() == entries.len());
    assert!(super::filter_search_entries(&entries, "   ").is_err());
    assert!(crate::cli::parse_search_query("   ").is_err());
    assert_eq!(crate::cli::parse_search_query("ok").unwrap(), "ok");
}
