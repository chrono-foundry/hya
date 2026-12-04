#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use serde_json::{Value, json};

use super::*;

const HOST: &str = "proto/hya/native/v3/host.proto";
const CONTRACT: &str = "proto/hya/native/v3/contract.proto";
const METHOD: &str = "  rpc SessionExists(SessionRef) returns (SessionExistsResponse) {\n    option (hya.native.v3.method_id) = 1;\n  }\n";
const INTERFACE: &str = "service OAuthHost {\n  option (hya.native.v3.interface_id) = 203;\n  option (hya.native.v3.interface_revision) = 2;\n\n  rpc Post(PostRequest) returns (PostResponse) {\n    option (hya.native.v3.method_id) = 1;\n  }\n\n  rpc SaveCredential(SaveCredentialRequest) returns (OAuthCredentialReceipt) {\n    option (hya.native.v3.method_id) = 2;\n  }\n}\n";
const PROVIDER: &str = "proto/hya/native/v3/provider.proto";

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let root = crate::gen_api::workspace_root().unwrap();
        let fixture = Self(tempfile::tempdir().unwrap());
        let dir = fixture.0.path();
        let schemas = fs::read_dir(root.join("proto/hya/native/v3"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "proto"));
        for source in schemas.chain([
            root.join(HEADER),
            root.join(LEDGER_PATH),
            root.join("versions.toml"),
        ]) {
            let target = dir.join(source.strip_prefix(&root).unwrap());
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(source, target).unwrap();
        }
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn host_release(&self, minor: u64) {
        fs::write(
            self.path("versions.toml"),
            format!("version = \"0.{minor}.1\"\n"),
        )
        .unwrap();
    }

    fn replace(&self, file: &str, old: &str, new: &str) {
        let path = self.path(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(old),
            "{file} does not contain fixture marker {old}"
        );
        fs::write(path, text.replacen(old, new, 1)).unwrap();
    }

    fn ledger(&self, edit: impl FnOnce(&mut Value)) {
        let path = self.path(LEDGER_PATH);
        let mut table = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(&mut table);
        fs::write(path, serde_json::to_vec(&table).unwrap()).unwrap();
    }

    fn sync_dispatch(&self) -> Vec<u8> {
        let root = self.0.path();
        let descriptor = gen_native::compile_descriptor(root, root).unwrap();
        let live = gen_native::interfaces(&descriptor).unwrap();
        let (_, expected) = gen_native::dispatch_sources(&live).unwrap();
        let header = fs::read_to_string(self.path(HEADER)).unwrap();
        let (_, rest) = header.split_once(START).unwrap();
        let (current, _) = rest.split_once(END).unwrap();
        self.replace(
            HEADER,
            &format!("{START}{current}{END}"),
            &format!("{START}{expected}{END}"),
        );
        descriptor
    }

    fn rejects(&self, baseline: &[u8], diagnostic: &str) {
        let error = check(self.0.path(), baseline).unwrap_err();
        assert!(
            format!("{error:#}").contains(diagnostic),
            "expected {diagnostic:?}, got {error:#}"
        );
    }
}

#[test]
fn check_abi_v3() {
    run(Vec::new()).unwrap();
}

#[test]
fn breaking_proto_edits() {
    for (file, before, after, diagnostic) in [
        (HOST, "bool exists = 1;", "", "changed or removed field"),
        (
            HOST,
            "bool exists = 1;",
            "bool exists = 2;",
            "changed or removed field",
        ),
        (
            HOST,
            "bool exists = 1;",
            "string exists = 1;",
            "changed or removed field",
        ),
        (
            HOST,
            "bool exists = 1;",
            "uint32 exists = 1;",
            "changed or removed field",
        ),
        (
            HOST,
            "bool exists = 1;",
            "optional bool exists = 1;",
            "changed or removed field",
        ),
        (
            CONTRACT,
            "ENCODING_PROTOJSON = 2;",
            "",
            "changed enum values",
        ),
        (
            CONTRACT,
            "ENCODING_PROTOJSON = 2;",
            "ENCODING_PROTOJSON = 3;",
            "changed enum values",
        ),
        (
            CONTRACT,
            "ENCODING_PROTOJSON = 2;",
            "ENCODING_REUSED = 2;",
            "changed enum values",
        ),
        (
            HOST,
            METHOD,
            "",
            "changed or removed hya.native.v3.host.SessionStore.SessionExists",
        ),
        (
            HOST,
            "method_id) = 1;",
            "method_id) = 99;",
            "changed or removed hya.native.v3.host.SessionStore.SessionExists",
        ),
        (
            HOST,
            "rpc SessionExists(SessionRef)",
            "rpc SessionExists(Empty)",
            "changed or removed hya.native.v3.host.SessionStore.SessionExists",
        ),
        (
            HOST,
            "returns (SessionExistsResponse)",
            "returns (Empty)",
            "changed or removed hya.native.v3.host.SessionStore.SessionExists",
        ),
        (
            HOST,
            "rpc SessionExists(",
            "rpc Reassigned(",
            "changed or removed hya.native.v3.host.SessionStore.SessionExists",
        ),
        (
            HOST,
            "interface_id) = 1;",
            "interface_id) = 99;",
            "removed interface",
        ),
        (
            HOST,
            "service SessionStore {",
            "service Reassigned {",
            "reassigned interface ID",
        ),
        (
            PROVIDER,
            INTERFACE,
            "",
            "removed interface hya.native.v3.provider.OAuthHost",
        ),
        (
            HOST,
            "interface_revision) = 2;",
            "interface_revision) = 1;",
            "requires a revision beyond its interface",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.replace(file, before, after);
        fixture.rejects(BASELINE, diagnostic);
    }
}

#[test]
fn breaking_c_edits() {
    for (before, after) in [
        (
            "    hya_v3_call_fn call;\n    hya_v3_cancel_fn cancel;",
            "    hya_v3_cancel_fn cancel;\n    hya_v3_call_fn call;",
        ),
        (
            "    hya_v3_conduit_drain_batch_fn conduit_drain_batch;\n",
            "",
        ),
        (
            "    hya_v3_cancel_call_fn cancel_call;\n} hya_v3_bundle_table_t;",
            "} hya_v3_bundle_table_t;",
        ),
        ("    uint32_t header_size;", "    uint64_t header_size;"),
        (
            "    size_t slab_offset;\n    size_t payload_len;",
            "    size_t payload_len;\n    size_t slab_offset;",
        ),
        (
            "    size_t payload_len;",
            "    size_t payload_len;\n    uint64_t extra;",
        ),
        (
            "typedef uint64_t hya_v3_handle_t;",
            "typedef int64_t hya_v3_handle_t;",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.replace(HEADER, before, after);
        fixture.rejects(BASELINE, "changed C ABI signature");
    }
}

#[test]
fn changed_c_dispatch_assignment() {
    let fixture = Fixture::new();
    fixture.replace(
        HEADER,
        "#define HYA_V3_INTERFACE_SESSION_STORE 1",
        "#define HYA_V3_INTERFACE_SESSION_STORE 2",
    );
    fixture.rejects(BASELINE, "C dispatch IDs differ");
}

#[test]
fn optional_field_method_and_new_revisions_are_compatible() {
    let fixture = Fixture::new();
    // Inserting an optional field ahead of an existing one changes its
    // synthetic oneof index while leaving the published field unchanged.
    fixture.replace(
        HOST,
        "  optional uint64 next_after = 2;",
        "  optional string note = 3;\n  optional uint64 next_after = 2;",
    );
    fixture.replace(
        HOST,
        "interface_id) = 1;",
        "interface_id) = 1;\n  option (hya.native.v3.interface_revision) = 2;",
    );
    fixture.replace(HOST, METHOD, &format!("{METHOD}\n  rpc AddedMethod(Empty) returns (Empty) {{\n    option (hya.native.v3.method_id) = 14;\n    option (hya.native.v3.introduced_in) = 2;\n  }}\n"));
    fixture.replace(PROVIDER, INTERFACE, &format!("{INTERFACE}\nservice AddedInterface {{\n  option (hya.native.v3.interface_id) = 204;\n  rpc AddedRpc(Empty) returns (Empty) {{ option (hya.native.v3.method_id) = 1; }}\n}}\n"));
    fixture.sync_dispatch();
    fixture.rejects(BASELINE, "ledger revision must be 2");
    fixture.ledger(|ledger| {
        let interfaces = ledger["interfaces"].as_array_mut().unwrap();
        interfaces[0]["revision"] = json!(2);
        interfaces[0]["methods"].as_array_mut().unwrap().push(
            json!({"name": "AddedMethod", "id": 14, "revision": 2, "introduced_in": "0.55.0"}),
        );
        interfaces.push(json!({
            "name": "hya.native.v3.provider.AddedInterface", "id": 204, "revision": 1,
            "introduced_in": "0.55.0",
            "methods": [{"name": "AddedRpc", "id": 1, "revision": 1, "introduced_in": "0.55.0"}]
        }));
    });
    assert_eq!(check(fixture.0.path(), BASELINE).unwrap(), (29, 122));
}

#[test]
fn retirement_requires_a_release_after_the_three_minor_window() {
    for (file, declaration, interface_id) in [(HOST, METHOD, 1), (PROVIDER, INTERFACE, 203)] {
        let fixture = Fixture::new();
        fixture.replace(file, declaration, "");
        fixture.sync_dispatch();
        let retire = |remove_after: &str| {
            fixture.ledger(|ledger| {
                let interface = ledger["interfaces"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|row| row["id"] == interface_id)
                    .unwrap();
                let row = if interface_id == 1 {
                    &mut interface["methods"][0]
                } else {
                    interface
                };
                row["deprecated_in"] = json!("0.55.0");
                row["remove_after"] = json!(remove_after);
                row["retired"] = json!(true);
            });
        };
        retire("0.57.0");
        fixture.host_release(57);
        fixture.rejects(BASELINE, "at least three host minor releases");
        retire("0.58.0");
        fixture.rejects(BASELINE, "retirement requires a host release after 0.58.0");
        fixture.host_release(58);
        fixture.rejects(BASELINE, "retirement requires a host release after 0.58.0");
        fixture.host_release(59);
        check(fixture.0.path(), BASELINE).unwrap();
    }
}

#[test]
fn deprecation_status_changes_after_remove_after_minor() {
    use hya_native_v3_wire::lifecycle::Lifecycle;

    let lifecycle = Lifecycle {
        introduced_in: "0.55.0",
        deprecated_in: Some("0.55.0"),
        remove_after: Some("0.58.0"),
        retired: false,
    };
    assert_eq!(lifecycle.status(57), "deprecated");
    assert_eq!(lifecycle.status(58), "deprecated");
    assert_eq!(lifecycle.status(59), "removable");
}

#[test]
fn ledger_rejects_misspelled_lifecycle_keys() {
    for (key, value) in [
        ("deprecatd_in", json!("0.55.0")),
        ("remove_aftr", json!("0.58.0")),
        ("retierd", json!(false)),
    ] {
        for method in [false, true] {
            let fixture = Fixture::new();
            fixture.ledger(|ledger| {
                let interface = &mut ledger["interfaces"][0];
                let row = if method {
                    &mut interface["methods"][0]
                } else {
                    interface
                };
                row[key] = value.clone();
            });
            fixture.rejects(BASELINE, &format!("unknown field `{key}`"));
        }
    }
}

#[test]
fn retired_dispatch_ids_stay_reserved_after_baseline_refresh() {
    const LAST_METHOD: &str = "  rpc AllowedWorkspaceRoots(Empty) returns (AllowedWorkspaceRootsResponse) {\n    option (hya.native.v3.method_id) = 13;\n  }\n";
    for (file, declaration, interface_id) in [(HOST, LAST_METHOD, 1), (PROVIDER, INTERFACE, 203)] {
        let fixture = Fixture::new();
        fixture.host_release(59);
        fixture.replace(file, declaration, "");
        let refreshed = fixture.sync_dispatch();
        fixture.ledger(|ledger| {
            let interface = ledger["interfaces"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["id"] == interface_id)
                .unwrap();
            let row = if interface_id == 1 {
                interface["methods"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|row| row["id"] == 13)
                    .unwrap()
            } else {
                interface
            };
            row["deprecated_in"] = json!("0.55.0");
            row["remove_after"] = json!("0.58.0");
            row["retired"] = json!(true);
        });
        check(fixture.0.path(), &refreshed).unwrap();
        if interface_id == 1 {
            let reassigned = LAST_METHOD
                .replace("AllowedWorkspaceRoots(", "Reassigned(")
                .replace(
                    "method_id) = 13;",
                    "method_id) = 13;\n    option (hya.native.v3.introduced_in) = 2;",
                );
            fixture.replace(HOST, METHOD, &format!("{METHOD}\n{reassigned}"));
            fixture.replace(
                HOST,
                "interface_id) = 1;",
                "interface_id) = 1;\n  option (hya.native.v3.interface_revision) = 2;",
            );
            fixture.ledger(|ledger| ledger["interfaces"][0]["revision"] = json!(2));
        } else {
            let path = fixture.path(file);
            let original = fs::read_to_string(&path).unwrap();
            let reassigned = INTERFACE.replace("service OAuthHost", "service Reassigned");
            fs::write(path, format!("{original}\n{reassigned}")).unwrap();
        }
        fixture.sync_dispatch();
        fixture.rejects(
            &refreshed,
            if interface_id == 1 {
                "reused retired method ID 13"
            } else {
                "reused retired interface ID 203"
            },
        );
    }
}

#[test]
fn retired_field_number_stays_reserved_after_baseline_refresh() {
    let fixture = Fixture::new();
    fixture.replace(HOST, "bool exists = 1;", "bool exists = 1;\n  reserved 7;");
    fixture.ledger(|ledger| {
        ledger["reserved_fields"]["hya.native.v3.host.SessionExistsResponse"] = json!([7]);
    });
    check(fixture.0.path(), BASELINE).unwrap();
    fixture.replace(HOST, "reserved 7;", "optional string reused = 7;");
    fixture.rejects(
        BASELINE,
        "field tag 7 in hya.native.v3.host.SessionExistsResponse must remain reserved",
    );
}
