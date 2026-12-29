//! Bundles in a Registry v2 directory that tests serve from disk.

use std::fs;
use std::path::Path;

use hya_bundle_package::bundle::{BundleSource, SourceFile};
use hya_bundle_package::package::write_public_package;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

pub(super) fn write_json(path: &Path, json: &Value) {
    write(path, serde_json::to_vec(json).unwrap());
}

pub(super) fn release(
    root: &Path,
    name: &str,
    version: &str,
    requires: &[&str],
    native: bool,
) -> Value {
    let mut manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, publisher: acme, version: {version} }}\n"
    );
    if !requires.is_empty() {
        let ids: Vec<_> = requires
            .iter()
            .map(|spec| spec.split_once('@').map_or(*spec, |(id, _)| id))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        manifest.push_str(&format!("requires: {}\n", json!(ids)));
    }
    let mut files = Vec::new();
    let runtime = if native {
        manifest.push_str("runtime: { kind: native, abi_version: 3, library: libfixture.so }\n");
        files.push(SourceFile::new(
            "libfixture.so",
            crate::package_fixture::native_library_fixture(crate::version::TARGET),
        ));
        "native"
    } else {
        "static"
    };
    files.push(SourceFile::new("bundle.yaml", manifest.into_bytes()));
    let mut artifact = write_artifact(root, name, version, files);
    if native {
        artifact["target"] = json!(crate::version::TARGET);
        artifact["abi_major"] = json!(3);
    }
    json!({
        "version": version, "published_at": "2026-01-01T00:00:00Z", "requires": requires,
        "runtime_kind": runtime, "artifacts": [artifact]
    })
}

pub(super) fn write_artifact(
    root: &Path,
    name: &str,
    version: &str,
    files: Vec<SourceFile>,
) -> Value {
    let bytes = write_public_package(&BundleSource::new(name, files)).unwrap();
    let filename = format!("{name}-{version}.hyabundle");
    let path = format!("v2/artifacts/{filename}");
    write(&root.join(&path), &bytes);
    json!({
        "target": "any", "filename": filename, "download_url": path,
        "sha256": hex::encode(Sha256::digest(&bytes)), "size_bytes": bytes.len()
    })
}

pub(super) fn bundle(root: &Path, name: &str, versions: &[Value], tier: &str) {
    write_json(
        &root.join(format!("v2/bundles/acme/{name}.json")),
        &json!({
            "schema_version": 2, "id": format!("acme/{name}"), "publisher": "acme",
            "versions": versions, "trust_tier": tier,
        }),
    );
}
