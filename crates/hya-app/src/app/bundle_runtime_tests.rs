use super::bundle_runtime::{BundleRuntimeConfig, BundleRuntimeParts, prepare_source};
use crate::core_kernel::CoreError;
use std::collections::BTreeMap;
#[tokio::test]
async fn disabled_native_runtime_reports_the_bundle_without_loading_a_library() -> anyhow::Result<()>
{
    use crate::app::bundle_config::BundleConfigResolver;
    use crate::app::installed_bundle_refresh::ActiveBundles;
    use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};

    let manifest = r#"kind: Bundle
schema_version: 2
identity: { id: test/native, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 2, min_revision: 1 }
    - { interface_id: 203, min_revision: 2 }
  library: native/provider.so
  capabilities: [providers]
"#;
    let catalog = prepare_package(BundleSource::new(
        "disabled-native",
        vec![
            SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec()),
            SourceFile::new("native/provider.so", b"not a library".to_vec()),
        ],
    ))?;
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("config.toml");
    let location =
        BundleConfigResolver::new(file.clone(), BTreeMap::new()).location("test/native")?;
    let config = BundleRuntimeConfig::capture(catalog.bundle(), None, location);
    let source = prepare_source(
        &catalog,
        BundleRuntimeParts {
            reads: None,
            host_runtime: None,
            official: false,
            preload_process: None,
        },
        &config,
    )
    .await;
    let reason = "native bundle test/native requires the native-v3 feature";
    assert!(matches!(source, Err(CoreError::Invalid(ref message)) if message == reason));
    let active = ActiveBundles {
        installed: vec![catalog],
        ..Default::default()
    };
    let kinds = super::provider_loader::load_from_file(&active, &file)
        .await?
        .kinds;
    assert_eq!(
        kinds.unavailable().collect::<Vec<_>>(),
        [("test/native", reason)]
    );
    Ok(())
}
