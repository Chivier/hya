use hya_proto_build::codegen;

fn main() -> anyhow::Result<()> {
    let (_, schema) = codegen::build("proto/hya/relay/v1")?;
    tonic_build::configure().compile_fds(schema)?;
    Ok(())
}
