//! `hya/hashline` composed over `hya/bare`: loading this bundle's library
//! (the cdylib Cargo builds in this invocation) over the standard tools leaves
//! `read`, `write`, `edit`, and `grep` with this bundle and `bash` and `skill`
//! with `hya/bare`; `rewrite` and `todo` stay kernel-exclusive.

#![allow(clippy::unwrap_used)]

#[test]
fn hashline_replaces_the_standard_file_tools_and_bash_stays_bare() {
    hya_bundle_prepare::install_source_preparer();
    let registry = hya_engine::kernel::tools::standard_registry();
    hya_tool_loader::load_native_bundles(
        &registry,
        &["hya/hashline"],
        hya_tool_loader::noop_host_runtime(),
    )
    .unwrap();
    for tool in hya_engine::kernel::tools::builtin() {
        let name = tool.name();
        let expected = match name {
            hya_engine::kernel::tools::REWRITE | hya_engine::kernel::tools::TODO => {
                assert!(registry.get(name).is_none(), "{name}");
                continue;
            }
            hya_engine::kernel::tools::BASH => "hya/bare",
            _ => "hya/hashline",
        };
        assert_eq!(
            registry.builtin_bundle_origin(name),
            Some(expected),
            "{name}"
        );
    }
    assert_eq!(
        registry.builtin_bundle_origin(hya_engine::kernel::tools::SKILL),
        Some("hya/bare")
    );
}
