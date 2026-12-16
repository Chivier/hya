fn compile_v3_fixture(dir: &std::path::Path, mode: u32) -> Vec<u8> {
    let library = dir.join(format!("fixture{}", std::env::consts::DLL_SUFFIX));
    let source = dir.join("test_v3_bundle.c");
    std::fs::write(
        &source,
        if mode == 14 {
            include_str!("v3_prefix.c")
        } else {
            include_str!("test_v3_bundle.c")
        },
    )
    .unwrap();
    if mode == 14 {
        std::fs::write(dir.join("v3_prefix.h"), include_str!("v3_prefix.h")).unwrap();
    }
    std::fs::write(
        dir.join("hya_bundle.h"),
        include_str!("../../../hya-native-v3-wire/include/hya_bundle.h"),
    )
    .unwrap();
    std::fs::write(dir.join("v3_rpc.c"), include_str!("v3_rpc.c")).unwrap();
    std::fs::write(dir.join("v3_extensions.c"), include_str!("v3_extensions.c")).unwrap();
    std::fs::write(
        dir.join("v3_tool_fixture.c"),
        include_str!("v3_tool_fixture.c"),
    )
    .unwrap();
    let sanitize = std::env::var_os("HYA_V3_TEST_ASAN").is_some();
    let mut compiler = std::process::Command::new(if sanitize { "clang" } else { "cc" });
    if sanitize {
        compiler.args(["-fsanitize=address", "-fno-omit-frame-pointer"]);
    }
    let output = compiler
        .args([
            "-std=c11",
            "-shared",
            "-fPIC",
            "-pthread",
            &format!("-DMODE={mode}"),
        ])
        .arg(&source)
        .arg("-o")
        .arg(&library)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(library).unwrap()
}
