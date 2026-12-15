//! Build from the same descriptor shipped in the standalone bundle SDK.
#[path = "src/dispatch_gen.rs"]
mod dispatch_gen;
#[path = "src/protojson_gen.rs"]
mod protojson_gen;

use prost::Message;

fn main() -> anyhow::Result<()> {
    println!("cargo:rerun-if-changed=src/gen/descriptor.bin");
    let bytes = include_bytes!("src/gen/descriptor.bin").as_slice();
    let schema = prost_types::FileDescriptorSet::decode(bytes)?;
    let (rust, _) = dispatch_gen::dispatch_sources(&dispatch_gen::interfaces(bytes)?)?;
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(out.join("dispatch.rs"), rust)?;
    protojson_gen::configure(
        &schema,
        protojson_gen::Contract {
            pkg: dispatch_gen::PACKAGE,
            root: "crate::wire",
            deny: false,
            btree: true,
        },
    )?
    .compile_fds(schema)?;
    Ok(())
}
