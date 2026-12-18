//! Layout 3 shipped without the directory, but some experimental layout 3
//! archives also contained the real facade. A legacy re-export has no src/lib.rs.
use std::error::Error;
use std::fs;
use std::path::Path;

fn main() -> Result<(), Box<dyn Error>> {
    const MANIFEST: &str = "../../../.abi-sdk-v3/abi-manifest.json";
    println!("cargo:rustc-check-cfg=cfg(hya_bus)");
    println!("cargo:rustc-check-cfg=cfg(hya_binary_driver)");
    println!("cargo:rerun-if-changed={MANIFEST}");
    let sdk: serde_json::Value = serde_json::from_slice(&fs::read(MANIFEST)?)?;
    let facade = Path::new("../../../.abi-sdk-v3/crates/hya-bus");
    println!("cargo:rerun-if-changed={}", facade.display());
    let layout = sdk["sdk_layout"].as_u64().unwrap_or(1);
    if layout >= 4 || (layout == 3 && facade.join("src/lib.rs").is_file()) {
        println!("cargo:rustc-cfg=hya_bus");
        if sdk["sdk_features"]
            .as_array()
            .is_some_and(|features| features.iter().any(|feature| feature == "binary_driver"))
        {
            println!("cargo:rustc-cfg=hya_binary_driver");
        }
    }
    Ok(())
}
