"""Expose the pinned pre-directory SDK through the common Rust import path.

Only the unpacked build copy is touched. Never modify the SDK archive, its
identity, lockfile, manifest, or the negotiated set of host interfaces.
"""
import argparse
import json
from pathlib import Path


def prepare(sdk: Path, *, require_release=False) -> None:
    manifest = json.loads((sdk / "abi-manifest.json").read_bytes())
    layout = manifest.get("sdk_layout", 1)
    facade = sdk / "crates/hya-bus"
    if manifest["abi_major"] != 3 or type(layout) is not int or layout not in (1, 2, 3, 4):
        raise ValueError("Unsupported native SDK")
    # 0.67 shipped layout 3 without a directory. Some experimental archives
    # used the same number but already packaged the facade.
    if layout == 4 or (layout == 3 and (facade / "src/lib.rs").is_file()):
        if not ((facade / "Cargo.toml").is_file() and (facade / "src/lib.rs").is_file()
                and not (facade / "legacy.rs").exists()):
            raise ValueError("Expected the packaged hya-bus crate")
        features = manifest.get("sdk_features")
        if require_release and (layout != 4 or not isinstance(features, list) or "binary_driver" not in features):
            raise ValueError("Release requires SDK layout 4 with binary_driver")
        return
    if require_release:
        raise ValueError("Release requires SDK layout 4 with binary_driver")

    # Earlier layouts support BundleAuthor/Router, without directory calls.
    # Isolate this local re-export from the signed SDK's workspace members.
    if not (sdk / "crates/hya-bundle-sdk/Cargo.toml").is_file():
        raise ValueError("Legacy SDK missing hya-bundle-sdk")
    if (facade / "legacy.rs").is_file() and (facade / "Cargo.toml").is_file():
        return
    facade.mkdir()
    (facade / "Cargo.toml").write_text(
        """[workspace]

[package]
name = "hya-bus"
version = "0.0.0"
edition = "2021"
publish = false

[lib]
path = "legacy.rs"

[dependencies]
hya-bundle-sdk = { path = "../hya-bundle-sdk" }
"""
    )
    (facade / "legacy.rs").write_text("pub use hya_bundle_sdk::*;\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--require-release", action="store_true",
                        help="Validate the release SDK without installing any compatibility shim")
    prepare(Path(".abi-sdk-v3"), require_release=parser.parse_args().require_release)
