//! Generate the client and wire types directly from the versioned v2 schemas.
#[path = "../hya-native-v3-wire/src/protojson_gen.rs"]
mod protojson_gen;

#[path = "../../proto/hya/codegen.rs"]
mod codegen;

#[path = "../../proto/hya/v2_contract.rs"]
pub mod contract;

fn main() -> anyhow::Result<()> {
    let (files, schema) = codegen::build("proto/hya/v2")?;
    if std::env::var_os("CARGO_FEATURE_SERVER").is_some() {
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
        let routes = contract::grpc_routes(&contract::parse_contract(&files)?)?;
        std::fs::write(out.join("grpc_generated.rs"), routes)?;
    }
    let config = protojson_gen::configure(
        &schema,
        protojson_gen::Contract {
            pkg: "hya.v2",
            root: "crate::v2",
            deny: true,
            btree: false,
        },
    )?;
    tonic_build::configure()
        .build_client(true)
        .client_mod_attribute(".", "#[cfg(feature = \"client\")]")
        .build_server(false)
        .compile_well_known_types(true)
        .extern_path(".google.protobuf", "crate::protobuf")
        .compile_fds_with_config(config, schema)?;
    Ok(())
}
