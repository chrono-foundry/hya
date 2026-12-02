fn compile_v3_fixture(dir: &std::path::Path, mode: u32) -> Vec<u8> {
    let library = dir.join(format!("fixture{}", std::env::consts::DLL_SUFFIX));
    let source = dir.join("test_v3_bundle.c");
    std::fs::write(&source, include_str!("test_v3_bundle.c")).unwrap();
    std::fs::write(
        dir.join("hya_bundle.h"),
        include_str!("../../../hya-native-v3-wire/include/hya_bundle.h"),
    )
    .unwrap();
    let output = std::process::Command::new("cc")
        .args(["-std=c11", "-shared", "-fPIC", &format!("-DMODE={mode}")])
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
