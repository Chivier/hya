//! Integration tests for `hya-backend`, built as one binary; each module covers one area.
#![recursion_limit = "256"]

mod acp_cli;
mod app;
mod bare_launch;
mod bare_runtime;
mod break_glass;
mod bridge_cli;
mod bundle;
mod bundle_api;
mod bundle_cli;
#[path = "../../../../tests/fixtures/bundle_source.rs"]
mod bundle_source;
mod bundle_tooling;
mod bundle_trust_verification;
mod common;
mod compat_agent_cli;
mod config_cli;
mod core;
mod db_ownership;
mod db_writers;
mod deadline_stream;
mod doubles;
mod engine;
mod environment;
#[path = "../../../../tests/fixtures/events.rs"]
mod events;
#[cfg(unix)]
mod fault_injection;
#[path = "../../../../tests/fixtures/engine.rs"]
mod fixtures;
#[cfg(unix)]
mod hot_reload_reclaim;
#[cfg(unix)]
mod hot_reload_server;
mod http_retry_body;
mod installed_cli;
mod loop_cli;
mod lsp_runtime;
mod migrate_cli;
mod permissions_cli;
mod plugin;
mod profiles;
mod provider;
mod provider_cli;
#[path = "../../../../tests/fixtures/provider_test_support.rs"]
pub mod provider_test_support;
mod proxy_cli;
mod relay;
mod relay_doctor;
mod release_install;
mod serve_daemon;
mod serve_grpc;
mod serve_lock;
mod serve_relay;
mod server;
mod sessions_cli;
mod store;
#[path = "../../../../tests/fixtures/store.rs"]
mod test_store;
mod tool;
#[cfg(unix)]
mod update_abi;
mod v2_no_process_cwd;
mod workflow_cli;

#[test]
fn abi_info_reports_the_running_binary_identity() -> anyhow::Result<()> {
    let hya = common::hya_bin();
    let output = std::process::Command::new(&hya)
        .args(["abi", "info", "--json"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(info["hya_version"], hya_backend::version::VERSION);
    assert_eq!(info["target"], hya_backend::version::TARGET);
    assert_eq!(info["abi_major"], hya_backend::tool_loader::ABI_VERSION_V3);
    for &(interface, id, revision) in hya_backend::tool_loader::ABI_V3_REVISIONS {
        assert_eq!(info["interfaces"][interface], id);
        assert_eq!(info["revisions"][interface], revision);
    }

    let table = info["interface_table"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing ABI interface table"))?;
    let ledger: hya_native_v3_wire::lifecycle::Ledger =
        serde_json::from_str(hya_native_v3_wire::lifecycle::LEDGER)?;
    assert_eq!(table.len(), ledger.interfaces.len());
    let host_minor = semver::Version::parse(hya_backend::version::VERSION)?.minor;
    for (row, interface) in table.iter().zip(&ledger.interfaces) {
        assert_eq!(row["name"], interface.name);
        assert_eq!(row["id"], interface.id);
        assert_eq!(row["revision"], interface.revision);
        assert_eq!(row["introduced_in"], interface.introduced_in);
        assert_eq!(row["status"], interface.lifecycle().status(host_minor));
        let methods = row["methods"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing ABI method rows"))?;
        assert_eq!(methods.len(), interface.methods.len());
        for (method, expected) in methods.iter().zip(&interface.methods) {
            assert_eq!(method["name"], expected.name);
            assert_eq!(method["id"], expected.id);
            assert_eq!(method["revision"], expected.revision);
            assert_eq!(method["introduced_in"], expected.introduced_in);
            assert_eq!(
                method["deprecated_in"],
                serde_json::json!(expected.deprecated_in)
            );
            assert_eq!(
                method["remove_after"],
                serde_json::json!(expected.remove_after)
            );
            assert_eq!(
                method["status"],
                if interface.retired {
                    "retired"
                } else {
                    expected.lifecycle().status(host_minor)
                }
            );
        }
    }

    let output = std::process::Command::new(&hya)
        .args(["abi", "info"])
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("abi_semver={}", hya_backend::version::ABI_VERSION))
    );
    assert!(stdout.contains("INTRODUCED  DEPRECATED  REMOVE AFTER  STATUS"));
    for interface in &ledger.interfaces {
        assert!(stdout.lines().any(|line| line.ends_with(&interface.name)));
        for method in &interface.methods {
            assert!(
                stdout
                    .lines()
                    .any(|line| line.ends_with(&format!("   {}", method.name)))
            );
        }
    }
    Ok(())
}
