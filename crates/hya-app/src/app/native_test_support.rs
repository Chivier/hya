//! Shared native examples used by codec, CLI and host integration tests.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use crate::bundle::{BundleSource, PreparedCatalog, SourceFile};
use std::sync::OnceLock;

#[path = "../../../../tests/fixtures/native_library.rs"]
pub(super) mod native_library;

pub(super) fn peer_library(name: &str) -> Vec<u8> {
    let file = format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let path = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|p| p.join("examples").join(&file))
        .find(|p| p.is_file())
        .expect("Cargo must build the test peer example");
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join(&file);
    let stripped = native_library::strip(&path, &out).is_ok();
    std::fs::read(if stripped { &out } else { &path }).unwrap()
}

pub(super) fn provider_catalog() -> &'static PreparedCatalog {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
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
        let lib_bytes = peer_library("test_v3_provider_peer");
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

pub(super) fn host_catalog() -> &'static PreparedCatalog {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| prepare_host_peer(1))
}

fn host_peer_library_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| peer_library("test_v3_host_peer"))
}

pub(super) fn prepare_host_peer(revision: u8) -> PreparedCatalog {
    let library = host_peer_library_bytes().to_vec();
    crate::bundle::prepare::prepare_package(BundleSource::new(
            "test-host-peer",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    br#"kind: Bundle
schema_version: 2
identity: { id: test/host-peer, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 1, min_revision: 1 }
    - { interface_id: 2, min_revision: 1 }
    - { interface_id: 3, min_revision: 1 }
    - { interface_id: 4, min_revision: 1 }
    - { interface_id: 5, min_revision: 1 }
    - { interface_id: 6, min_revision: 1 }
    - { interface_id: 7, min_revision: 1 }
  optional_interfaces:
    - { interface_id: 11, min_revision: 1 }
    - { interface_id: 14, min_revision: 1 }
    - { interface_id: 15, min_revision: 1 }
  library: native/libhost-peer.so
  capabilities: [apis, hooks, services]
resources:
  hooks:
    - { id: permission.approve, path: approve.json }
    - { id: interaction.requested, path: observe.json }
    - { id: interaction.resolved, path: observe.json }
permission_modes:
  - { id: careful, title: Careful, description: Approves reads }
default_agent: build
agents:
  - path: agents/build.md
  - path: agents/worker.md
"#
                    .as_slice(),
                ),
                SourceFile::new("native/libhost-peer.so", library),
                SourceFile::new("approve.json", "{}"),
                SourceFile::new("observe.json", "{}"),
                SourceFile::new(
                    "agents/build.md",
                    format!("---\nid: build\nrole: main\ncan_spawn: [worker]\n---\nUse tools. Fixture revision {revision}.\n"),
                ),
                SourceFile::new(
                    "agents/worker.md",
                    b"---\nid: worker\nrole: subagent\n---\nHandle delegated task.\n".as_slice(),
                ),
            ],
        ))
        .unwrap()
}

/// The host peer's agent without its library, for turns that must not wait
/// for the peer's synchronization hooks.
pub(super) fn agent_only_catalog() -> PreparedCatalog {
    crate::bundle::prepare::prepare_package(BundleSource::new(
        "driver-agent",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity: { id: test/host-peer, version: 1.0.0, publisher: test }
default_agent: build
agents: [{ id: build, role: main, prompt: build.md }]
"#,
            ),
            SourceFile::new("build.md", "Follow the user's request."),
        ],
    ))
    .unwrap()
}
