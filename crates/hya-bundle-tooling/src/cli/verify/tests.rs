#![allow(clippy::unwrap_used)]

#[test]
fn pack_writes_deterministic_archive_and_rejects_bad_paths() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src-bundle");
    std::fs::create_dir_all(src.join("commands")).unwrap();
    std::fs::create_dir_all(src.join("agents")).unwrap();
    std::fs::write(
        src.join("bundle.yaml"),
        "kind: Bundle\nschema_version: 2\nidentity: { id: acme/pack-demo, version: 1.2.3, publisher: acme }\nruntime: { kind: static }\nresources:\n  commands: [{ id: hello, path: commands/hello.md }]\nagents:\n  - path: agents/helper.md\n",
    )
    .unwrap();
    std::fs::write(
        src.join("commands/hello.md"),
        "---\nname: hello\ndescription: Say hi\n---\nHello $ARGUMENTS\n",
    )
    .unwrap();
    std::fs::write(
        src.join("agents/helper.md"),
        "---\nid: pack-helper\nrole: subagent\ndescription: Helper\n---\nBe helpful.\n",
    )
    .unwrap();
    // Undeclared test/readme file should not prevent packing.
    std::fs::write(src.join("README.md"), "# Demo\n").unwrap();

    let out_a = dir.path().join("out/a.hyabundle");
    let out_b = dir.path().join("out/b.hyabundle");
    super::pack(&src, &out_a).unwrap();
    super::pack(&src, &out_b).unwrap();
    let bytes_a = std::fs::read(&out_a).unwrap();
    let bytes_b = std::fs::read(&out_b).unwrap();
    assert_eq!(bytes_a, bytes_b);
    let inspected = hya_bundle::inspect_public_package(&bytes_a).unwrap();
    assert_eq!(inspected.bundles()[0].identity().id, "acme/pack-demo");
    assert_eq!(inspected.bundles()[0].commands().len(), 1);

    // Reject bad output extension and non-dir source.
    assert!(super::pack(&src, &dir.path().join("bad.zip")).is_err());
    assert!(super::pack(&out_a, &dir.path().join("c.hyabundle")).is_err());
}
