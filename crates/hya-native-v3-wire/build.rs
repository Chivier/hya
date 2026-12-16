//! Build from the same descriptor shipped in the standalone bundle SDK.
use hya_proto_build::{dispatch, protojson};
use prost::Message;

fn main() -> anyhow::Result<()> {
    println!("cargo:rerun-if-changed=src/gen/descriptor.bin");
    let bytes = include_bytes!("src/gen/descriptor.bin").as_slice();
    let schema = prost_types::FileDescriptorSet::decode(bytes)?;
    let (rust, _) = dispatch::dispatch_sources(&dispatch::interfaces(bytes)?)?;
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(out.join("dispatch.rs"), rust)?;
    protojson::configure(
        &schema,
        protojson::Contract {
            pkg: dispatch::PACKAGE,
            root: "crate::wire",
            deny: false,
            btree: true,
        },
    )?
    .compile_fds(schema)?;
    Ok(())
}
