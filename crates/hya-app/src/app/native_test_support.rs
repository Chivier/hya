//! Shared native provider example used by codec and host integration tests.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use crate::bundle::{BundleSource, PreparedCatalog, SourceFile};
use std::sync::OnceLock;

#[path = "../../../../tests/fixtures/native_library.rs"]
pub(super) mod native_library;

pub(super) fn provider_catalog() -> &'static PreparedCatalog {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let path = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|p| {
                p.join(format!(
                    "examples/{}test_v3_provider_peer{}",
                    std::env::consts::DLL_PREFIX,
                    std::env::consts::DLL_SUFFIX
                ))
            })
            .find(|p| p.is_file())
            .expect("Cargo must build the test peer example");
        let manifest = r#"kind: Bundle
schema_version: 2
identity: { id: test/provider-peer, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 2, min_revision: 1 }
    - { interface_id: 203, min_revision: 2 }
  optional_interfaces:
    - { interface_id: 12, min_revision: 2 }
  library: native/libprovider-peer.so
  capabilities: [providers, rewriters, tools, services]
"#;
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join(path.file_name().unwrap());
        let stripped = native_library::strip(&path, &out).is_ok();
        let lib_bytes = std::fs::read(if stripped { &out } else { &path }).unwrap();
        crate::bundle::prepare::prepare_package(BundleSource::new(
            "test-provider-peer",
            vec![
                SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec()),
                SourceFile::new("native/libprovider-peer.so", lib_bytes),
            ],
        ))
        .unwrap()
    })
}
