#![allow(clippy::unwrap_used)]

use super::*;
use crate::native_policy::LEDGER_PATH;
use serde_json::{Value, json};
use std::path::PathBuf;

const HOST: &str = "proto/hya/native/v3/host.proto";
const CONTRACT: &str = "proto/hya/native/v3/contract.proto";
const METHOD: &str = "  rpc SessionExists(SessionRef) returns (SessionExistsResponse) {\n    option (hya.native.v3.method_id) = 1;\n  }\n";
const INTERFACE: &str = "service OAuthHost {\n  option (hya.native.v3.interface_id) = 203;\n  option (hya.native.v3.interface_revision) = 2;\n\n  rpc Post(PostRequest) returns (PostResponse) {\n    option (hya.native.v3.method_id) = 1;\n  }\n\n  rpc SaveCredential(SaveCredentialRequest) returns (OAuthCredentialReceipt) {\n    option (hya.native.v3.method_id) = 2;\n  }\n}\n";
const PROVIDER: &str = "proto/hya/native/v3/provider.proto";

struct Fixture(tempfile::TempDir);
impl Fixture {
    fn new() -> Self {
        let root = crate::workspace::root();
        let f = Self(tempfile::tempdir().unwrap());
        let protos = fs::read_dir(root.join("proto/hya/native/v3"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "proto"));
        for src in protos.chain([
            root.join(HEADER),
            root.join(LEDGER_PATH),
            root.join("versions.toml"),
        ]) {
            let dst = f.0.path().join(src.strip_prefix(&root).unwrap());
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(src, dst).unwrap();
        }
        f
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
        let p = self.path(file);
        let t = fs::read_to_string(&p).unwrap();
        assert!(t.contains(old), "{file} missing {old}");
        fs::write(p, t.replacen(old, new, 1)).unwrap();
    }
    fn ledger(&self, edit: impl FnOnce(&mut Value)) {
        let p = self.path(LEDGER_PATH);
        let mut t = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        edit(&mut t);
        fs::write(p, serde_json::to_vec(&t).unwrap()).unwrap();
    }
    fn sync_dispatch(&self) -> Vec<u8> {
        let desc = gen_native::compile_descriptor(self.0.path(), self.0.path()).unwrap();
        let (_, exp) =
            gen_native::dispatch_sources(&gen_native::interfaces(&desc).unwrap()).unwrap();
        let h = fs::read_to_string(self.path(HEADER)).unwrap();
        let (cur, _) = h.split_once(START).unwrap().1.split_once(END).unwrap();
        self.replace(
            HEADER,
            &format!("{START}{cur}{END}"),
            &format!("{START}{exp}{END}"),
        );
        desc
    }
    fn rejects(&self, baseline: &[u8], diag: &str) {
        let err = check(self.0.path(), baseline).unwrap_err();
        assert!(
            format!("{err:#}").contains(diag),
            "expected {diag:?}, got {err:#}"
        );
    }
    fn rejects_with_descriptor(
        &self,
        baseline: &[u8],
        desc: &[u8],
        run_c_layout: bool,
        diag: &str,
    ) {
        let err = check_with_descriptor(self.0.path(), baseline, desc, run_c_layout).unwrap_err();
        assert!(
            format!("{err:#}").contains(diag),
            "expected {diag:?}, got {err:#}"
        );
    }
}

#[test]
fn rejects_breaking_proto_and_c_edits() {
    for (file, old, new, diag) in [
        (HOST, "bool exists = 1;", "", "changed or removed field"),
        (
            HOST,
            "bool exists = 1;",
            "string exists = 1;",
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
            "ENCODING_PROTOJSON = 3;",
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
            "service CatalogReader {\n  option (hya.native.v3.interface_id) = 6;\n  option (hya.native.v3.interface_revision) = 2;",
            "service CatalogReader {\n  option (hya.native.v3.interface_id) = 6;\n  option (hya.native.v3.interface_revision) = 1;",
            "requires a revision beyond its interface",
        ),
    ] {
        let f = Fixture::new();
        f.replace(file, old, new);
        f.rejects(BASELINE, diag);
    }

    static LIVE_DESC: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let live_desc = LIVE_DESC.get_or_init(|| {
        let f = Fixture::new();
        gen_native::compile_descriptor(f.0.path(), f.0.path()).unwrap()
    });

    for (old, new, run_c, diag) in [
        (
            "    hya_v3_call_fn call;\n    hya_v3_cancel_fn cancel;",
            "    hya_v3_cancel_fn cancel;\n    hya_v3_call_fn call;",
            true,
            "changed C ABI signature",
        ),
        (
            "    uint32_t header_size;",
            "    uint64_t header_size;",
            true,
            "changed C ABI signature",
        ),
        (
            "typedef uint64_t hya_v3_handle_t;",
            "typedef int64_t hya_v3_handle_t;",
            true,
            "changed C ABI signature",
        ),
        (
            "#define HYA_V3_INTERFACE_SESSION_STORE 1",
            "#define HYA_V3_INTERFACE_SESSION_STORE 2",
            false,
            "C dispatch IDs differ",
        ),
    ] {
        let f = Fixture::new();
        f.replace(HEADER, old, new);
        f.rejects_with_descriptor(BASELINE, live_desc, run_c, diag);
    }
}

#[test]
fn compatible_additions_and_ledger_validation() {
    let f = Fixture::new();
    let (interfaces, methods) = check(f.0.path(), BASELINE).unwrap();
    f.replace(
        HOST,
        "  optional uint64 next_after = 2;",
        "  optional string note = 3;\n  optional uint64 next_after = 2;",
    );
    f.replace(
        HOST,
        "interface_id) = 1;",
        "interface_id) = 1;\n  option (hya.native.v3.interface_revision) = 2;",
    );
    f.replace(HOST, METHOD, &format!("{METHOD}\n  rpc AddedMethod(Empty) returns (Empty) {{\n    option (hya.native.v3.method_id) = 14;\n    option (hya.native.v3.introduced_in) = 2;\n  }}\n"));
    f.replace(PROVIDER, INTERFACE, &format!("{INTERFACE}\nservice AddedInterface {{\n  option (hya.native.v3.interface_id) = 204;\n  rpc AddedRpc(Empty) returns (Empty) {{ option (hya.native.v3.method_id) = 1; }}\n}}\n"));
    let added_desc = f.sync_dispatch();
    f.rejects_with_descriptor(BASELINE, &added_desc, false, "ledger revision must be 2");
    f.ledger(|l| {
        let ifaces = l["interfaces"].as_array_mut().unwrap();
        ifaces[0]["revision"] = json!(2);
        ifaces[0]["methods"].as_array_mut().unwrap().push(json!({"name": "AddedMethod", "id": 14, "revision": 2, "introduced_in": "0.55.0"}));
        ifaces.push(json!({"name": "hya.native.v3.provider.AddedInterface", "id": 204, "revision": 1, "introduced_in": "0.55.0", "methods": [{"name": "AddedRpc", "id": 1, "revision": 1, "introduced_in": "0.55.0"}]}));
    });
    assert_eq!(
        check_with_descriptor(f.0.path(), BASELINE, &added_desc, true).unwrap(),
        (interfaces + 1, methods + 2)
    );

    // Misspelled ledger keys rejected & reserved field tags enforced
    let f2 = Fixture::new();
    f2.ledger(|l| l["interfaces"][0]["deprecatd_in"] = json!("0.55.0"));
    f2.rejects_with_descriptor(BASELINE, BASELINE, false, "unknown field `deprecatd_in`");

    let f3 = Fixture::new();
    f3.replace(HOST, "bool exists = 1;", "bool exists = 1;\n  reserved 7;");
    f3.ledger(|l| l["reserved_fields"]["hya.native.v3.host.SessionExistsResponse"] = json!([7]));
    let reserved_desc = gen_native::compile_descriptor(f3.0.path(), f3.0.path()).unwrap();
    check_with_descriptor(f3.0.path(), BASELINE, &reserved_desc, false).unwrap();
    f3.replace(HOST, "reserved 7;", "optional string reused = 7;");
    let reused_desc = gen_native::compile_descriptor(f3.0.path(), f3.0.path()).unwrap();
    f3.rejects_with_descriptor(
        BASELINE,
        &reused_desc,
        false,
        "field tag 7 in hya.native.v3.host.SessionExistsResponse must remain reserved",
    );
}

#[test]
fn retirement_window_and_id_reservation() {
    use hya_native_v3_wire::lifecycle::Lifecycle;
    let lc = Lifecycle {
        introduced_in: "0.55.0",
        deprecated_in: Some("0.55.0"),
        remove_after: Some("0.58.0"),
        retired: false,
    };
    assert_eq!(
        (lc.status(57), lc.status(58), lc.status(59)),
        ("deprecated", "deprecated", "removable")
    );

    for (file, decl, iid) in [(HOST, METHOD, 1), (PROVIDER, INTERFACE, 203)] {
        let f = Fixture::new();
        f.replace(file, decl, "");
        let desc = f.sync_dispatch();
        let versions: toml::Table =
            toml::from_str(&fs::read_to_string(f.path("versions.toml")).unwrap()).unwrap();
        let current = semver::Version::parse(versions["version"].as_str().unwrap())
            .unwrap()
            .minor;
        let remove_after = current + 3;
        let retire = |rem| {
            f.ledger(|l| {
                let iface = l["interfaces"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r["id"] == iid)
                    .unwrap();
                let row = if iid == 1 {
                    &mut iface["methods"][0]
                } else {
                    iface
                };
                row["deprecated_in"] = json!(format!("0.{current}.0"));
                row["remove_after"] = json!(format!("0.{rem}.0"));
                row["retired"] = json!(true);
            })
        };
        retire(remove_after - 1);
        f.host_release(remove_after - 1);
        f.rejects_with_descriptor(BASELINE, &desc, false, "at least three host minor releases");
        retire(remove_after);
        let too_early = format!("retirement requires a host release after 0.{remove_after}.0");
        f.rejects_with_descriptor(BASELINE, &desc, false, &too_early);
        f.host_release(remove_after);
        f.rejects_with_descriptor(BASELINE, &desc, false, &too_early);
        f.host_release(remove_after + 1);
        check_with_descriptor(f.0.path(), BASELINE, &desc, false).unwrap();
    }

    // Retired ID cannot be reused after baseline refresh
    let f = Fixture::new();
    f.replace(PROVIDER, INTERFACE, "");
    let refreshed = f.sync_dispatch();
    f.ledger(|l| {
        let row = l["interfaces"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|r| r["id"] == 203)
            .unwrap();
        row["deprecated_in"] = json!("0.55.0");
        row["remove_after"] = json!("0.58.0");
        row["retired"] = json!(true);
    });
    check_with_descriptor(f.0.path(), &refreshed, &refreshed, false).unwrap();
    let orig = fs::read_to_string(f.path(PROVIDER)).unwrap();
    fs::write(
        f.path(PROVIDER),
        format!(
            "{orig}\n{}",
            INTERFACE.replace("service OAuthHost", "service Reassigned")
        ),
    )
    .unwrap();
    let reassigned = f.sync_dispatch();
    f.rejects_with_descriptor(
        &refreshed,
        &reassigned,
        false,
        "reused retired interface ID 203",
    );
}
